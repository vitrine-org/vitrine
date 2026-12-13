//! The live application: widget windows beneath the desktop icons, the script
//! and render loop, the tray icon, power-aware pausing and Explorer restarts.
//!
//! Everything runs on the main (STA) thread except the input hook, the system
//! metrics collector, the icon-geometry poller and network requests, which
//! report back through a channel and wake the loop with `WM_APP_WAKE`.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use vitrine_desktop::input::{
    self, PointerEvent, PointerKind, RoutingState, Target, WM_VITRINE_POINTER,
};
use vitrine_desktop::monitors::{self, Monitor};
use vitrine_desktop::shell::{self, DesktopLayer};
use vitrine_desktop::window;
use vitrine_render::backdrop::BackdropCache;
use vitrine_render::compose::WindowVisual;
use vitrine_render::gpu::Gpu;
use vitrine_render::scene::NodeId;
use vitrine_render::style::Transform2D;
use vitrine_system::{Collector, Metric};
use vitrine_widgets::config::Config;
use vitrine_widgets::layout::{Instance, Layout};
use vitrine_widgets::package::{self, InstalledPackage};
use vitrine_widgets::paths;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
};
use windows::Win32::UI::Shell::{QUERY_USER_NOTIFICATION_STATE, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::edit::EditMode;
use crate::grid::Geometry;
use crate::i18n::t;
use crate::instance::{Effect, WidgetInstance};
use crate::shellapi::{self, Item, Tray};

pub const HOST_CLASS: PCWSTR = w!("VitrineHost");
const WIDGET_CLASS: PCWSTR = w!("VitrineWidget");
/// Broadcast-free reload request: posted to the host window by `vitrine install`
/// and the control panel after they change packages, layout or settings.
pub const RELOAD_MESSAGE: PCWSTR = w!("Vitrine.Reload");
/// Runs a menu command (`wparam` = command id) in the running instance.
pub const COMMAND_MESSAGE: PCWSTR = w!("Vitrine.Command");
const HOTKEY_EDIT: i32 = 1;

const WM_APP_WAKE: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const TIMER_REATTACH: usize = 1;
const TIMER_POWER: usize = 2;
const TIMER_RELAYOUT: usize = 3;
const TIMER_DEV: usize = 4;
/// Slideshow/Spotlight check while some widget shows glass.
const TIMER_WALLPAPER: usize = 5;
const WALLPAPER_POLL_MS: u32 = 60_000;

/// `vitrine --dev <dir>`: an unpacked package loaded on top of the installed
/// ones and restarted whenever its files change.
pub static DEV_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Latest modification time of any file under `dir`.
fn tree_stamp(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut latest = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                stack.push(e.path());
            } else if let Ok(t) = meta.modified() {
                latest = latest.max(Some(t));
            }
        }
    }
    latest
}

const WTS_SESSION_LOCK: u32 = 0x7;
const WTS_SESSION_UNLOCK: u32 = 0x8;

/// Messages queued by the window procedures and handled by [`Runtime::tick`]
/// (so that no procedure ever needs to borrow the runtime).
#[derive(Debug)]
pub enum HostMsg {
    Pointer(PointerEvent),
    Tray(u32, POINT),
    Timer(usize),
    TaskbarCreated,
    DisplayChanged,
    Reload,
    Command(u32),
    SessionLocked(bool),
    DisplayOn(bool),
    AppearanceChanged,
    /// The desktop wallpaper changed (behind `backdropFilter` glass).
    WallpaperChanged,
    Edit(crate::edit::Input),
}

enum Event {
    Fetch {
        instance: String,
        payload: String,
    },
    /// A size variant of the edit sheet rendered off-screen (premultiplied BGRA).
    SheetPreview {
        key: String,
        w: u32,
        h: u32,
        bgra: Arc<Vec<u8>>,
    },
    Prompt {
        instance: String,
        payload: String,
    },
    System(Value),
}

thread_local! {
    static INBOX: RefCell<VecDeque<HostMsg>> = const { RefCell::new(VecDeque::new()) };
    static MESSAGES: RefCell<(u32, u32, u32)> = const { RefCell::new((0, 0, 0)) };
}

fn push(msg: HostMsg) {
    INBOX.with_borrow_mut(|q| q.push_back(msg));
}

/// Queues a message for the next tick (used by other window procedures).
pub(crate) fn push_host(msg: HostMsg) {
    push(msg);
}

/// Size variants waiting to be rendered for the edit sheet: preview key,
/// package, widget and size in cells.
type SheetQueue = Arc<(
    Mutex<VecDeque<(String, InstalledPackage, String, (i32, i32))>>,
    Condvar,
)>;

/// A widget instance placed on the desktop.
struct Live {
    entry: Instance,
    key: u32,
    inst: WidgetInstance,
    window: Option<(HWND, WindowVisual)>,
    screen: RECT,
    scale: f32,
    force_paint: bool,
    hover: Option<NodeId>,
    pressed: Option<NodeId>,
    storage: Map<String, Value>,
    /// Package version the instance was created from (to detect upgrades).
    version: String,
    /// Running move/resize animation of the window.
    anim: Option<RectAnim>,
    /// The window was just created: fade and scale in after the first frame.
    appear: bool,
}

struct RectAnim {
    from: RECT,
    to: RECT,
    start: Instant,
    secs: f32,
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn lerp_rect(a: RECT, b: RECT, t: f32) -> RECT {
    let l = |x: i32, y: i32| (x as f32 + (y - x) as f32 * t).round() as i32;
    RECT {
        left: l(a.left, b.left),
        top: l(a.top, b.top),
        right: l(a.right, b.right),
        bottom: l(a.bottom, b.bottom),
    }
}

/// Moves/resizes a widget window to `r` (pixels); the widget re-lays out at the new size.
fn apply_rect(layer: Option<&DesktopLayer>, live: &mut Live, r: RECT) {
    if r == live.screen {
        return;
    }
    if live.inst.renderer.uses_backdrop() {
        // Glass shows the wallpaper behind the window, which moved.
        live.force_paint = true;
    }
    let (ow, oh) = rect_size(&live.screen);
    let (nw, nh) = rect_size(&r);
    if (ow, oh) != (nw, nh) {
        live.inst
            .set_size(nw as f32 / live.scale, nh as f32 / live.scale);
        live.force_paint = true;
    }
    live.screen = r;
    if let (Some(layer), Some((hwnd, _))) = (layer, &live.window) {
        let _ = window::place(layer, *hwnd, r);
    }
}

pub struct Runtime {
    gpu: Gpu,
    dc: ID2D1DeviceContext,
    hinst: HINSTANCE,
    host: HWND,
    tray: Option<Tray>,
    layer: Option<DesktopLayer>,
    /// Wallpaper beneath the widgets under a replacement shell (see `backplate`).
    backplates: Vec<crate::backplate::Backplate>,
    monitors: Vec<Monitor>,
    packages: Vec<InstalledPackage>,
    pub(crate) layout: Layout,
    config: Config,
    widgets: Vec<Live>,
    next_key: u32,
    collector: Collector,
    routing: Arc<RwLock<RoutingState>>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    locked: bool,
    display_off: bool,
    fullscreen: bool,
    user_paused: bool,
    edit: Option<EditMode>,
    /// Edit mode fading out, dropped at the deadline.
    edit_closing: Option<(EditMode, Instant)>,
    /// Rendered size variants of the edit sheet, by preview key (kept across
    /// sessions of edit mode), the renderer's queue and whether it runs.
    sheet_previews: HashMap<String, (u32, u32, Arc<Vec<u8>>)>,
    sheet_queue: SheetQueue,
    sheet_worker: bool,
    /// The gallery's last package tab (a package id), kept for the session.
    gallery_tab: Option<String>,
    /// Windows minimized for edit mode, restored when it ends.
    peek: Option<crate::peek::Peek>,
    /// Removed widgets fading out.
    dying: Vec<(Live, Instant)>,
    quit: bool,
    dev_stamp: Option<std::time::SystemTime>,
    /// Blurred wallpapers for `backdropFilter`, shared by all widgets.
    backdrops: BackdropCache,
    wallpaper_timer: bool,
    /// Widget count at the last backdrop sweep.
    swept_count: usize,
}

fn storage_path(instance: &str) -> PathBuf {
    paths::data_dir()
        .join("storage")
        .join(format!("{instance}.json"))
}

fn rect_size(r: &RECT) -> (u32, u32) {
    (
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    )
}

fn wake(host: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(host as *mut _)),
            WM_APP_WAKE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

impl Runtime {
    fn new(hinst: HINSTANCE, host: HWND) -> Result<Runtime, String> {
        let gpu = Gpu::new(true).map_err(|e| format!("graphics: {e}"))?;
        let dc = gpu.new_context().map_err(|e| format!("graphics: {e}"))?;
        let (tx, rx) = channel();
        let host_id = host.0 as isize;
        let collector = {
            let tx = tx.clone();
            Collector::start(move |snapshot| {
                if tx.send(Event::System(snapshot)).is_ok() {
                    wake(host_id);
                }
            })
        };
        let routing = Arc::new(RwLock::new(RoutingState::default()));
        Ok(Runtime {
            gpu,
            dc,
            hinst,
            host,
            tray: None,
            layer: None,
            backplates: Vec::new(),
            monitors: monitors::monitors(),
            packages: Vec::new(),
            layout: Layout::default(),
            config: Config::load(&paths::config_path()).unwrap_or_default(),
            widgets: Vec::new(),
            next_key: 1,
            collector,
            routing,
            tx,
            rx,
            locked: false,
            display_off: false,
            fullscreen: false,
            user_paused: false,
            edit: None,
            edit_closing: None,
            sheet_previews: HashMap::new(),
            sheet_queue: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
            sheet_worker: false,
            gallery_tab: None,
            peek: None,
            dying: Vec::new(),
            quit: false,
            dev_stamp: DEV_DIR.get().and_then(|d| tree_stamp(d)),
            backdrops: BackdropCache::new(),
            wallpaper_timer: false,
            swept_count: 0,
        })
    }

    fn paused(&self) -> bool {
        is_paused(
            self.locked,
            self.display_off,
            self.fullscreen,
            self.user_paused,
        )
    }

    // ── packages and layout ───────────────────────────────────────────

    /// Installs packs shipped next to the executable (`packs\*.vitrine`) once per file.
    fn install_bundled(&self) {
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("packs")))
        else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let marker = paths::packages_dir().join(".bundled.json");
        let mut seen: Map<String, Value> = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut changed = false;
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "vitrine") {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let stamp = e.metadata().map(|m| m.len()).unwrap_or(0);
            if seen.get(&name).and_then(Value::as_u64) == Some(stamp) {
                continue;
            }
            // Never replace a newer copy (e.g. one updated from the Store).
            match package::install_unless_older(&path, &paths::packages_dir()) {
                Ok(Some(p)) => log::info!(
                    "installed bundled pack {} {}",
                    p.manifest.id,
                    p.manifest.version
                ),
                Ok(None) => log::info!("bundled pack {name}: a same or newer version is installed"),
                Err(e) => log::error!("bundled pack {name}: {e}"),
            }
            seen.insert(name, stamp.into());
            changed = true;
        }
        if changed {
            let _ = std::fs::write(&marker, Value::Object(seen).to_string());
        }
    }

    fn package(&self, id: &str) -> Option<&InstalledPackage> {
        self.packages.iter().find(|p| p.manifest.id == id)
    }

    fn geometry(&self, monitor: &str) -> Option<Geometry> {
        monitors::resolve(&self.monitors, monitor)
            .map(|m| Geometry::for_monitor(&self.layout.grid, m))
    }

    fn primary_geometry(&self) -> Option<Geometry> {
        self.geometry("primary")
    }

    /// First run: a clock and a system monitor in the top-right corner.
    fn seed_layout(&mut self) {
        let Some(g) = self.primary_geometry() else {
            return;
        };
        let Some(pkg) = self.package("dev.vitrine.essentials").cloned() else {
            return;
        };
        // Essentials 3 is the Conky column; older bundles had a clock and a
        // system monitor. Otherwise whatever the pack starts with.
        let mut seeds: Vec<&str> = ["conky", "clock", "system"]
            .into_iter()
            .filter(|id| pkg.widget(id).is_some())
            .collect();
        if seeds.contains(&"conky") {
            seeds.truncate(1);
        }
        if seeds.is_empty() {
            seeds.extend(pkg.manifest.widgets.first().map(|w| w.id.as_str()));
        }
        let mut y = 0;
        for wid in seeds {
            if let Some(w) = pkg.widget(wid) {
                let [cw, ch] = w.size.default;
                let (cw, ch) = (cw as i32, ch as i32);
                self.layout.instances.push(Instance {
                    id: vitrine_widgets::layout::new_instance_id(),
                    package: pkg.manifest.id.clone(),
                    widget: wid.into(),
                    monitor: "primary".into(),
                    x: (g.cols - cw).max(0),
                    y,
                    w: cw,
                    h: ch,
                    settings: Map::new(),
                });
                y += ch;
            }
        }
    }

    pub(crate) fn save_layout(&self) {
        if let Err(e) = self.layout.save(&paths::layout_path()) {
            log::error!("saving layout: {e}");
        }
    }

    /// Re-reads packages and layout from disk and reconciles running widgets.
    fn reload(&mut self) {
        self.config = Config::load(&paths::config_path()).unwrap_or_default();
        let before = crate::i18n::language();
        crate::i18n::init(self.config.language.as_deref());
        let relaunch = before != crate::i18n::language();
        self.packages = package::scan(&paths::packages_dir());
        if let Some(dir) = DEV_DIR.get() {
            match package::open_dir(dir) {
                Ok(dev) => {
                    self.packages.retain(|p| p.manifest.id != dev.manifest.id);
                    self.packages.push(dev);
                }
                Err(e) => log::error!("dev package {}: {e}", dir.display()),
            }
        }
        for p in &mut self.packages {
            p.manifest.localize(crate::i18n::language());
        }
        if relaunch {
            log::info!("language: {}", crate::i18n::language());
            for mut live in std::mem::take(&mut self.widgets) {
                Self::destroy_window(&mut live);
            }
        }
        let first_run = !paths::layout_path().exists();
        self.layout = Layout::load(&paths::layout_path()).unwrap_or_else(|e| {
            log::error!("layout.json: {e}; starting empty");
            Layout::default()
        });
        if first_run {
            self.seed_layout();
            self.save_layout();
        }
        self.place_dev_widgets();

        let wanted: Vec<Instance> = self.layout.instances.clone();
        // Drop widgets that disappeared, whose package changed, or failed to load.
        let mut i = 0;
        while i < self.widgets.len() {
            let live = &self.widgets[i];
            let keep = wanted.iter().any(|e| {
                e.id == live.entry.id
                    && e.package == live.entry.package
                    && e.widget == live.entry.widget
            }) && self
                .package(&live.entry.package)
                .is_some_and(|p| p.manifest.version == live.version);
            if keep {
                i += 1;
            } else {
                let mut live = self.widgets.remove(i);
                Self::destroy_window(&mut live);
            }
        }
        for entry in wanted {
            if let Some(live) = self.widgets.iter_mut().find(|l| l.entry.id == entry.id) {
                if live.entry.settings != entry.settings {
                    let settings = Self::settings_for(
                        self.packages
                            .iter()
                            .find(|p| p.manifest.id == entry.package),
                        &entry,
                    );
                    live.inst.set_settings(&settings);
                }
                live.entry = entry;
            } else {
                self.spawn(entry);
            }
        }
        self.relayout();
        self.update_plan();
    }

    /// Dev mode: every widget of the dev package gets an instance if it has none.
    fn place_dev_widgets(&mut self) {
        let Some(dir) = DEV_DIR.get() else { return };
        let Some(dev) = self.packages.iter().find(|p| p.dir == *dir).cloned() else {
            return;
        };
        let Some(g) = self.primary_geometry() else {
            return;
        };
        let mut changed = false;
        for w in &dev.manifest.widgets {
            if self
                .layout
                .instances
                .iter()
                .any(|i| i.package == dev.manifest.id && i.widget == w.id)
            {
                continue;
            }
            let (cw, ch) = (w.size.default[0] as i32, w.size.default[1] as i32);
            if let Some((x, y)) = self
                .layout
                .find_free_spot("primary", g.cols, g.rows, cw, ch)
            {
                self.layout.instances.push(Instance {
                    id: vitrine_widgets::layout::new_instance_id(),
                    package: dev.manifest.id.clone(),
                    widget: w.id.clone(),
                    monitor: "primary".into(),
                    x,
                    y,
                    w: cw,
                    h: ch,
                    settings: Map::new(),
                });
                changed = true;
            }
        }
        if changed {
            self.save_layout();
        }
    }

    /// Dev mode: restarts the dev package's widgets when its files change.
    fn check_dev(&mut self, last: &mut Option<std::time::SystemTime>) {
        let Some(dir) = DEV_DIR.get() else { return };
        let stamp = tree_stamp(dir);
        if stamp == *last {
            return;
        }
        let first = last.is_none();
        *last = stamp;
        if first {
            return;
        }
        log::info!("dev package changed: reloading");
        let dev_id = package::open_dir(dir).map(|p| p.manifest.id).ok();
        let mut i = 0;
        while i < self.widgets.len() {
            if Some(&self.widgets[i].entry.package) == dev_id.as_ref() {
                let mut live = self.widgets.remove(i);
                Self::destroy_window(&mut live);
            } else {
                i += 1;
            }
        }
        self.reload();
    }

    fn settings_for(pkg: Option<&InstalledPackage>, entry: &Instance) -> String {
        let mut settings = pkg
            .and_then(|p| {
                p.widget(&entry.widget)
                    .and_then(|w| p.read_settings_schema(w).ok().flatten())
            })
            .map(|s| s.defaults())
            .unwrap_or_default();
        settings.extend(entry.settings.clone());
        Value::Object(settings).to_string()
    }

    fn spawn(&mut self, entry: Instance) {
        let Some(pkg) = self.package(&entry.package) else {
            log::warn!("widget {} uses missing package {}", entry.id, entry.package);
            return;
        };
        let Some(g) = self.geometry(&entry.monitor) else {
            return;
        };
        let storage: Map<String, Value> = std::fs::read_to_string(storage_path(&entry.id))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let settings = Self::settings_for(Some(pkg), &entry);
        let size = g.dips(entry.w, entry.h);
        let version = pkg.manifest.version.clone();
        match WidgetInstance::new(
            &self.gpu,
            pkg,
            &entry.widget,
            &entry.id,
            &settings,
            &Value::Object(storage.clone()).to_string(),
            size,
        ) {
            Ok(inst) => {
                let key = self.next_key;
                self.next_key += 1;
                log::info!("started {}/{} ({})", entry.package, entry.widget, entry.id);
                self.widgets.push(Live {
                    entry,
                    key,
                    inst,
                    window: None,
                    screen: RECT::default(),
                    scale: g.scale,
                    force_paint: true,
                    hover: None,
                    pressed: None,
                    storage,
                    version,
                    anim: None,
                    appear: true,
                });
            }
            Err(e) => log::error!("widget {}: {e}", entry.id),
        }
    }

    fn destroy_window(live: &mut Live) {
        if let Some((hwnd, mut visual)) = live.window.take() {
            let _ = visual.release();
            drop(visual);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    /// Positions every widget window from the layout (creating windows when attached).
    pub(crate) fn relayout(&mut self) {
        let monitors = monitors::monitors();
        if let Some(layer) = &self.layer
            && crate::backplate::needed(layer)
            && (self.backplates.is_empty() || monitors != self.monitors)
        {
            // A changed wallpaper shows from the next display change or reattach.
            self.backplates.clear();
            self.backplates = crate::backplate::create(layer, &monitors, self.hinst, &self.gpu.wic);
        }
        self.monitors = monitors;
        let grid = self.layout.grid;
        for live in &mut self.widgets {
            if live.anim.is_some() {
                continue; // the animation owns the window until it settles
            }
            let Some(m) = monitors::resolve(&self.monitors, &live.entry.monitor) else {
                continue;
            };
            let g = Geometry::for_monitor(&grid, m);
            let (x, y, w, h) = g.clamp(live.entry.x, live.entry.y, live.entry.w, live.entry.h);
            let screen = g.rect(x, y, w, h);
            let size = g.dips(w, h);
            if live.inst.renderer.size() != size {
                live.inst.set_size(size.0, size.1);
            }
            let moved = screen != live.screen || g.scale != live.scale;
            live.screen = screen;
            live.scale = g.scale;
            let Some(layer) = &self.layer else { continue };
            match &live.window {
                Some((hwnd, _)) if moved => {
                    let _ = window::place(layer, *hwnd, screen);
                    live.force_paint = true;
                }
                Some(_) => {}
                None => match window::create_widget_window(layer, WIDGET_CLASS, self.hinst, screen)
                {
                    Ok(hwnd) => match WindowVisual::new(&self.gpu, hwnd) {
                        Ok(mut v) => {
                            let _ = v.set_opacity(&self.gpu, 0.0);
                            live.window = Some((hwnd, v));
                            live.force_paint = true;
                            live.appear = true;
                        }
                        Err(e) => {
                            log::error!("composition for {}: {e}", live.entry.id);
                            unsafe {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                    },
                    Err(e) => log::error!("window for {}: {e}", live.entry.id),
                },
            }
        }
        self.update_routing();
    }

    pub(crate) fn update_routing(&self) {
        if let Ok(mut r) = self.routing.write() {
            r.targets = self
                .widgets
                .iter()
                .filter(|l| {
                    l.inst.widget.interactive && l.window.is_some() && l.inst.failed.is_none()
                })
                .map(|l| Target {
                    key: l.key,
                    rect: l.screen,
                })
                .collect();
            r.suspended = self.edit.is_some();
        }
    }

    fn update_plan(&self) {
        let mut plan: HashMap<Metric, u32> = HashMap::new();
        for live in &self.widgets {
            if let Some((metrics, interval)) = &live.inst.subscription {
                for m in metrics.iter().filter_map(|m| m.parse::<Metric>().ok()) {
                    let e = plan.entry(m).or_insert(*interval);
                    *e = (*e).min(*interval);
                }
            }
        }
        self.collector.set_plan(plan.into_iter().collect());
    }

    // ── desktop attachment ────────────────────────────────────────────

    fn attach(&mut self) {
        match shell::locate(Duration::from_secs(3)) {
            Ok(layer) => {
                log::info!("attached to desktop ({:?})", layer.kind);
                self.layer = Some(layer);
                self.relayout();
            }
            Err(e) => {
                log::error!("desktop not found: {e}; retrying");
                unsafe {
                    SetTimer(Some(self.host), TIMER_REATTACH, 3000, None);
                }
            }
        }
    }

    fn detach(&mut self) {
        for live in &mut self.widgets {
            Self::destroy_window(live);
            live.hover = None;
            live.pressed = None;
        }
        self.layer = None;
        self.backplates.clear();
        self.update_routing();
    }

    // ── loop ──────────────────────────────────────────────────────────

    /// Handles queued work, runs scripts and paints. Returns how long the loop may sleep.
    fn tick(&mut self) -> u32 {
        while let Some(msg) = INBOX.with_borrow_mut(|q| q.pop_front()) {
            self.handle(msg);
            if self.quit {
                return 0;
            }
        }
        let mut plan_changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Fetch { instance, payload } => {
                    if let Some(l) = self.widgets.iter_mut().find(|l| l.entry.id == instance) {
                        l.inst.deliver("fetch", &payload);
                    }
                }
                Event::SheetPreview { key, w, h, bgra } => {
                    if let Some(edit) = &mut self.edit {
                        edit.add_preview(key.clone(), w, h, bgra.clone());
                    }
                    self.sheet_previews.insert(key, (w, h, bgra));
                }
                Event::Prompt { instance, payload } => {
                    if let Some(l) = self.widgets.iter_mut().find(|l| l.entry.id == instance) {
                        l.inst.deliver("prompt", &payload);
                        l.force_paint = true;
                    }
                }
                Event::System(snapshot) => {
                    let Value::Object(all) = snapshot else {
                        continue;
                    };
                    for l in &mut self.widgets {
                        let Some((metrics, _)) = &l.inst.subscription else {
                            continue;
                        };
                        let part: Map<String, Value> = all
                            .iter()
                            .filter(|(k, _)| metrics.contains(k))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        if !part.is_empty() {
                            l.inst.deliver("system", &Value::Object(part).to_string());
                        }
                    }
                }
            }
        }

        let paused = self.paused();
        let mut timeout = u32::MAX;
        let host_id = self.host.0 as isize;
        let now_i = Instant::now();
        self.dying.retain_mut(|(live, deadline)| {
            let done = now_i >= *deadline;
            if done {
                Self::destroy_window(live);
            }
            !done
        });
        if !self.dying.is_empty() {
            timeout = timeout.min(30);
        }
        if self.edit_closing.as_ref().is_some_and(|(_, d)| now_i >= *d) {
            self.edit_closing = None;
        }
        if self.edit_closing.is_some() {
            timeout = timeout.min(30);
        }
        let mut settled = false;
        let mut painted = false;
        let mut device_lost = false;
        for live in &mut self.widgets {
            let Some(a) = &live.anim else { continue };
            let t = (a.start.elapsed().as_secs_f32() / a.secs).min(1.0);
            let r = lerp_rect(a.from, a.to, ease_out(t));
            if t >= 1.0 {
                live.anim = None;
                settled = true;
            } else {
                timeout = timeout.min(8);
            }
            apply_rect(self.layer.as_ref(), live, r);
        }
        if settled {
            self.update_routing();
        }
        for i in 0..self.widgets.len() {
            let live = &mut self.widgets[i];
            if !paused {
                live.inst.fire_timers();
            }
            for effect in live.inst.pump() {
                match effect {
                    Effect::Subscribe { .. } => plan_changed = true,
                    Effect::Fetch {
                        id,
                        url,
                        method,
                        headers,
                        body,
                    } => {
                        let tx = self.tx.clone();
                        let instance = live.entry.id.clone();
                        std::thread::spawn(move || {
                            let payload =
                                crate::net::perform(id, &method, &url, &headers, body.as_deref())
                                    .to_string();
                            if tx.send(Event::Fetch { instance, payload }).is_ok() {
                                wake(host_id);
                            }
                        });
                    }
                    Effect::StorageSet { key, value } => {
                        match value {
                            Some(v) => live.storage.insert(key, Value::String(v)),
                            None => live.storage.remove(&key),
                        };
                        let path = storage_path(&live.entry.id);
                        let _ = std::fs::create_dir_all(path.parent().unwrap());
                        if let Err(e) =
                            std::fs::write(&path, Value::Object(live.storage.clone()).to_string())
                        {
                            log::warn!("storage for {}: {e}", live.entry.id);
                        }
                    }
                    Effect::OpenUrl(url) => {
                        if url.starts_with("https://") || url.starts_with("http://") {
                            shellapi::open(&url);
                        }
                    }
                    Effect::Prompt { id, options } => {
                        let tx = self.tx.clone();
                        let instance = live.entry.id.clone();
                        let at = (live.screen.left, live.screen.bottom + 8);
                        std::thread::spawn(move || {
                            let value = crate::prompt::ask(&options, at);
                            let payload =
                                serde_json::json!({ "id": id, "value": value }).to_string();
                            if tx.send(Event::Prompt { instance, payload }).is_ok() {
                                wake(host_id);
                            }
                        });
                    }
                }
            }
            if paused && !live.force_paint {
                continue;
            }
            let now = live.inst.now();
            if let Some((_, visual)) = &mut live.window
                && (live.force_paint || live.inst.renderer.needs_paint(now))
            {
                let (pw, ph) = rect_size(&live.screen);
                let scale = live.scale;
                let gpu = &self.gpu;
                // Glass: prepare the blurred wallpaper of the monitor under the widget.
                let filters = live.inst.renderer.prepare(now).to_vec();
                let glass = if filters.is_empty() {
                    None
                } else {
                    if self.backdrops.store.is_stale() {
                        self.backdrops
                            .store
                            .set_sources(crate::glass::sources(&self.monitors));
                    }
                    crate::glass::monitor_at(&self.monitors, &live.screen).map(|m| {
                        self.backdrops
                            .ensure(&self.dc, &gpu.wic, &m.device, &filters);
                        let offset = (
                            (live.screen.left - m.rect.left) as f32,
                            (live.screen.top - m.rect.top) as f32,
                        );
                        (m.device.clone(), offset)
                    })
                };
                let backdrops = &self.backdrops;
                let renderer = &mut live.inst.renderer;
                let result = visual.draw(gpu, &self.dc, pw, ph, |dc, origin| {
                    let view = glass.as_ref().map(|(monitor, (ox, oy))| {
                        backdrops.view(monitor, Transform2D::translate(-ox, -oy).then(origin))
                    });
                    renderer.paint(
                        gpu,
                        dc,
                        Transform2D::scale(scale, scale).then(origin),
                        now,
                        view.as_ref(),
                    )
                });
                painted = true;
                if let Err(e) = result {
                    log::error!("paint {}: {e}", live.entry.id);
                    device_lost |= is_device_lost(&e);
                } else if live.appear {
                    live.appear = false;
                    let _ = visual.animate_opacity(gpu, 0.0, 1.0, 0.28);
                    let center = (pw as f32 / 2.0, ph as f32 / 2.0);
                    let _ = visual.animate_scale(gpu, center, 0.94, 1.0, 0.34);
                }
                live.force_paint = false;
                if live.inst.renderer.needs_paint(now + 16.0) {
                    timeout = timeout.min(16);
                }
            }
            if !paused && let Some(ms) = live.inst.script.next_timer_in() {
                timeout = timeout.min(ms.min(u32::MAX as u64) as u32);
            }
        }
        if plan_changed {
            self.update_plan();
        }
        if device_lost {
            self.recover_device();
            return 0;
        }
        if painted || self.widgets.len() != self.swept_count {
            self.sweep_backdrops();
        }
        if self.edit.is_some() {
            let items = self.edit_items();
            if let Some(edit) = &mut self.edit {
                timeout = timeout.min(edit.paint(&self.gpu, &self.dc, &items));
            }
            self.queue_sheet_previews();
        }
        timeout
    }

    /// Hands the sizes the edit sheet shows to the preview renderer, newest
    /// first (the selection just changed to them); results come back as
    /// `Event::SheetPreview` and stay cached for the next sessions.
    fn queue_sheet_previews(&mut self) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        let jobs = edit.preview_jobs();
        if jobs.is_empty() {
            return;
        }
        let jobs: Vec<(String, InstalledPackage, String, (i32, i32))> = jobs
            .into_iter()
            .filter_map(|j| {
                let pkg = self.packages.iter().find(|p| p.manifest.id == j.package)?;
                Some((j.key, pkg.clone(), j.widget, j.size))
            })
            .collect();
        let queue = self.sheet_queue.clone();
        {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            for job in jobs.into_iter().rev() {
                q.push_front(job);
            }
            cv.notify_one();
        }
        if self.sheet_worker {
            return;
        }
        self.sheet_worker = true;
        let tx = self.tx.clone();
        let host_id = self.host.0 as isize;
        let _ = std::thread::Builder::new()
            .name("vitrine-sheet-previews".into())
            .stack_size(8 << 20)
            .spawn(move || {
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                    );
                }
                let (lock, cv) = &*queue;
                loop {
                    let job = {
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(j) = q.pop_front() {
                                break j;
                            }
                            q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let (key, pkg, widget, (cw, ch)) = job;
                    let size = crate::headless::cells_to_dips(cw.max(1) as u32, ch.max(1) as u32);
                    let overrides = crate::headless::preview_settings(&pkg, &widget);
                    let result = crate::headless::render_rgba(
                        &pkg,
                        &widget,
                        size,
                        1.25,
                        overrides.as_deref(),
                        500,
                        true,
                        &crate::glass::Backdrop::Solid(0x1F1F1F),
                    );
                    let (w, h, rgba) = match result {
                        Ok(r) => r,
                        Err(e) => {
                            log::warn!("sheet preview {key}: {e}");
                            continue;
                        }
                    };
                    let mut bgra = Vec::with_capacity(rgba.len());
                    for px in rgba.as_chunks::<4>().0 {
                        let a = px[3] as u32;
                        let m = |c: u8| ((c as u32 * a + 127) / 255) as u8;
                        bgra.extend_from_slice(&[m(px[2]), m(px[1]), m(px[0]), px[3]]);
                    }
                    let ev = Event::SheetPreview {
                        key,
                        w,
                        h,
                        bgra: Arc::new(bgra),
                    };
                    if tx.send(ev).is_ok() {
                        wake(host_id);
                    }
                }
            });
    }

    fn handle(&mut self, msg: HostMsg) {
        match msg {
            HostMsg::Pointer(ev) => self.pointer(ev),
            HostMsg::Tray(event, pt) => {
                if tray_opens_menu(event) {
                    self.tray_menu(pt);
                }
            }
            HostMsg::Timer(TIMER_REATTACH) => {
                unsafe {
                    let _ = KillTimer(Some(self.host), TIMER_REATTACH);
                }
                self.attach();
                if let Some(t) = &mut self.tray {
                    t.show();
                }
            }
            HostMsg::Timer(TIMER_RELAYOUT) => {
                unsafe {
                    let _ = KillTimer(Some(self.host), TIMER_RELAYOUT);
                }
                self.relayout();
                // Monitor sizes, positions or DPI may have changed.
                self.refresh_wallpapers(true);
            }
            HostMsg::Timer(TIMER_WALLPAPER) => {
                if !self.paused() {
                    self.refresh_wallpapers(false);
                }
            }
            HostMsg::Timer(TIMER_POWER) => self.check_power(),
            HostMsg::Timer(TIMER_DEV) => {
                let mut last = self.dev_stamp;
                self.check_dev(&mut last);
                self.dev_stamp = last;
            }
            HostMsg::Timer(_) => {}
            HostMsg::TaskbarCreated => {
                log::info!("Explorer restarted: re-attaching");
                // The new taskbar has no notification icons yet.
                if let Some(tray) = &mut self.tray {
                    tray.show();
                }
                self.detach();
                unsafe {
                    SetTimer(Some(self.host), TIMER_REATTACH, 1500, None);
                }
            }
            HostMsg::DisplayChanged => unsafe {
                // Coalesce bursts of display/DPI/work-area notifications.
                SetTimer(Some(self.host), TIMER_RELAYOUT, 300, None);
            },
            HostMsg::Reload => self.reload(),
            HostMsg::Command(cmd) => self.command(cmd, None),
            HostMsg::SessionLocked(l) => {
                self.locked = l;
                self.apply_pause();
            }
            HostMsg::DisplayOn(on) => {
                self.display_off = !on;
                self.apply_pause();
            }
            HostMsg::Edit(input) => self.edit_input(input),
            HostMsg::WallpaperChanged => self.refresh_wallpapers(true),
            HostMsg::AppearanceChanged => {
                shellapi::set_menu_theme(vitrine_script::appearance::is_dark());
                let json = vitrine_script::appearance::appearance_json();
                for l in &mut self.widgets {
                    l.inst.deliver("appearance", &json);
                }
            }
        }
    }

    // ── frosted glass ─────────────────────────────────────────────────

    /// Re-reads the wallpapers; widgets showing glass repaint if they changed.
    /// Without glass in use this only marks the sources stale (read on demand).
    /// `always` rebuilds even when the sources look unchanged (Explorer may
    /// rewrite the image in place within the same second).
    fn refresh_wallpapers(&mut self, always: bool) {
        if self.backdrops.store.is_empty() {
            self.backdrops.store.invalidate();
            return;
        }
        let mut changed = self
            .backdrops
            .store
            .set_sources(crate::glass::sources(&self.monitors));
        if always && !changed {
            self.backdrops.store.clear();
            changed = true;
        }
        if changed {
            log::debug!("wallpaper changed: repainting glass");
            for live in &mut self.widgets {
                if live.inst.renderer.uses_backdrop() {
                    live.force_paint = true;
                }
            }
        }
    }

    /// Frees the blurred wallpapers no widget uses any more, and runs the
    /// slideshow check only while some are in use.
    fn sweep_backdrops(&mut self) {
        self.swept_count = self.widgets.len();
        let monitors = &self.monitors;
        let used: Vec<(&str, &vitrine_render::style::BackdropFilter)> = self
            .widgets
            .iter()
            .filter(|l| l.window.is_some())
            .flat_map(|l| {
                let m = crate::glass::monitor_at(monitors, &l.screen);
                l.inst
                    .renderer
                    .backdrop_filters()
                    .iter()
                    .filter_map(move |f| m.map(|m| (m.device.as_str(), f)))
            })
            .collect();
        self.backdrops.store.retain_used(used);
        let want = !self.backdrops.store.is_empty();
        if want != self.wallpaper_timer {
            self.wallpaper_timer = want;
            unsafe {
                if want {
                    SetTimer(Some(self.host), TIMER_WALLPAPER, WALLPAPER_POLL_MS, None);
                } else {
                    let _ = KillTimer(Some(self.host), TIMER_WALLPAPER);
                }
            }
            log::debug!(
                "glass: {} bitmaps, {} KB",
                self.backdrops.store.len(),
                self.backdrops.bytes() / 1024
            );
        }
    }

    /// The GPU was reset or removed: rebuild the devices and every surface.
    fn recover_device(&mut self) {
        log::warn!("graphics device lost: recreating");
        let (gpu, dc) = match Gpu::new(true).and_then(|g| g.new_context().map(|dc| (g, dc))) {
            Ok(v) => v,
            Err(e) => {
                log::error!("graphics: {e}; retrying");
                unsafe {
                    SetTimer(Some(self.host), TIMER_RELAYOUT, 1000, None);
                }
                return;
            }
        };
        if let Some(edit) = self.edit.take() {
            self.gallery_tab = edit.tab();
        }
        self.edit_closing = None;
        if let Some(peek) = self.peek.take() {
            peek.restore();
        }
        for live in &mut self.widgets {
            Self::destroy_window(live);
        }
        for (live, _) in &mut self.dying {
            Self::destroy_window(live);
        }
        self.dying.clear();
        self.backdrops.store.clear();
        self.gpu = gpu;
        self.dc = dc;
        self.relayout();
    }

    fn apply_pause(&self) {
        let paused = self.paused();
        self.collector.set_paused(paused);
        log::debug!("paused: {paused}");
    }

    fn check_power(&mut self) {
        let state =
            unsafe { SHQueryUserNotificationState() }.unwrap_or(QUERY_USER_NOTIFICATION_STATE(5));
        let fullscreen = is_fullscreen_state(state.0);
        if fullscreen != self.fullscreen {
            self.fullscreen = fullscreen;
            self.apply_pause();
        }
        self.collector.set_interval_multiplier(interval_multiplier(
            vitrine_system::power::battery_saver(),
            self.config.pause_on_battery_saver,
            vitrine_system::power::on_battery,
        ));
    }

    // ── input ─────────────────────────────────────────────────────────

    fn pointer(&mut self, ev: PointerEvent) {
        let Some(i) = self.widgets.iter().position(|l| l.key == ev.key) else {
            return;
        };
        if ev.kind == PointerKind::RightUp {
            self.widget_menu(i, ev.pt);
            return;
        }
        let live = &mut self.widgets[i];
        let x = (ev.pt.x - live.screen.left) as f32 / live.scale;
        let y = (ev.pt.y - live.screen.top) as f32 / live.scale;
        let target = if ev.kind == PointerKind::Leave {
            None
        } else {
            live.inst.renderer.hit_test(x, y)
        };
        let send = |inst: &mut WidgetInstance, ty: &str, node: NodeId, dy: f32| {
            let json = serde_json::json!({ "type": ty, "target": node, "x": x, "y": y, "deltaY": dy, "button": 0 });
            inst.deliver("pointer", &json.to_string());
        };
        if target != live.hover {
            if let Some(old) = live.hover {
                send(&mut live.inst, "pointerleave", old, 0.0);
            }
            if let Some(new) = target {
                send(&mut live.inst, "pointerenter", new, 0.0);
            }
            live.hover = target;
        }
        let Some(node) = target else {
            if ev.kind == PointerKind::Up {
                live.pressed = None;
            }
            return;
        };
        match ev.kind {
            PointerKind::Move => send(&mut live.inst, "pointermove", node, 0.0),
            PointerKind::Down => {
                live.pressed = Some(node);
                send(&mut live.inst, "pointerdown", node, 0.0);
            }
            PointerKind::Up => {
                send(&mut live.inst, "pointerup", node, 0.0);
                if live.pressed.take() == Some(node) {
                    send(&mut live.inst, "click", node, 0.0);
                }
            }
            PointerKind::Wheel => send(
                &mut live.inst,
                "wheel",
                node,
                -(ev.wheel as f32) / 120.0 * 100.0,
            ),
            _ => {}
        }
    }

    // ── menus ─────────────────────────────────────────────────────────

    pub const CMD_EDIT: u32 = 1;
    const CMD_PAUSE: u32 = 2;
    const CMD_AUTOSTART: u32 = 3;
    const CMD_FOLDER: u32 = 4;
    pub const CMD_QUIT: u32 = 5;
    const CMD_PANEL: u32 = 6;
    const CMD_REMOVE: u32 = 7;
    const CMD_SITE: u32 = 8;
    pub const CMD_GALLERY: u32 = 9;
    const CMD_ADD: u32 = 1000;

    fn tray_menu(&mut self, pt: POINT) {
        let items = tray_items(
            &self.packages,
            self.edit.is_some(),
            self.user_paused,
            shellapi::autostart_enabled(),
        );
        let anchor = crate::flyout::Anchor::Above(pt);
        let cmd = crate::flyout::show(&self.gpu, &self.dc, self.hinst, anchor, &items, &menu_decor);
        // Tray clicks that arrived while the menu was open (the shell's own
        // follow-up notifications, or a click on the icon that closed it) must
        // not reopen it on top of whatever the command opens.
        drop_queued_tray_events();
        if let Some(cmd) = cmd {
            self.command(cmd, None);
        }
    }

    fn widget_menu(&mut self, i: usize, pt: POINT) {
        let items = widget_items();
        let anchor = crate::flyout::Anchor::Below(pt);
        if let Some(cmd) =
            crate::flyout::show(&self.gpu, &self.dc, self.hinst, anchor, &items, &menu_decor)
        {
            let id = self.widgets.get(i).map(|l| l.entry.id.clone());
            self.command(cmd, id);
        }
    }

    pub(crate) fn command(&mut self, cmd: u32, instance: Option<String>) {
        match MenuCommand::decode(cmd) {
            MenuCommand::Edit => self.toggle_edit(),
            MenuCommand::Pause => {
                self.user_paused = !self.user_paused;
                self.apply_pause();
            }
            MenuCommand::Autostart => {
                let on = !shellapi::autostart_enabled();
                if let Err(e) = shellapi::set_autostart(on) {
                    log::error!("autostart: {e}");
                }
                self.config.start_with_windows = on;
                let _ = self.config.save(&paths::config_path());
            }
            MenuCommand::Folder => shellapi::open(&paths::data_dir().to_string_lossy()),
            MenuCommand::Site => crate::open_panel_page("store"),
            MenuCommand::Gallery => self.open_gallery(),
            MenuCommand::Panel => crate::open_panel(instance.as_deref()),
            MenuCommand::Remove => {
                if let Some(id) = instance {
                    self.remove_instance(&id);
                }
            }
            MenuCommand::Quit => {
                self.quit = true;
                unsafe { PostQuitMessage(0) };
            }
            MenuCommand::Add(n) => {
                if let Some((pkg, wid)) = nth_widget(&self.packages, n) {
                    self.add_instance(&pkg, &wid);
                }
            }
            MenuCommand::Unknown => {}
        }
    }

    pub(crate) fn add_instance(&mut self, package: &str, widget: &str) {
        self.add_instance_at(package, widget, None, None);
    }

    /// Adds a widget at a cell span, or at `size` (its default size when None)
    /// in the first free place on the main monitor.
    pub(crate) fn add_instance_at(
        &mut self,
        package: &str,
        widget: &str,
        size: Option<(i32, i32)>,
        at: Option<(String, crate::edit::Cells)>,
    ) {
        let Some(g) = self.primary_geometry() else {
            return;
        };
        let Some(w) = self.package(package).and_then(|p| p.widget(widget)) else {
            return;
        };
        let (cw, ch) = size.unwrap_or((w.size.default[0] as i32, w.size.default[1] as i32));
        let (monitor, (x, y, cw, ch)) = match at {
            Some(spot) => spot,
            None => match self
                .layout
                .find_free_spot("primary", g.cols, g.rows, cw, ch)
            {
                Some((x, y)) => ("primary".to_string(), (x, y, cw, ch)),
                None => {
                    log::warn!("no free space for {package}/{widget}");
                    return;
                }
            },
        };
        let entry = Instance {
            id: vitrine_widgets::layout::new_instance_id(),
            package: package.into(),
            widget: widget.into(),
            monitor,
            x,
            y,
            w: cw,
            h: ch,
            settings: Map::new(),
        };
        self.layout.instances.push(entry.clone());
        self.save_layout();
        self.spawn(entry);
        self.relayout();
        self.update_plan();
    }

    pub(crate) fn remove_instance(&mut self, id: &str) {
        self.layout.instances.retain(|i| i.id != id);
        self.save_layout();
        if let Some(pos) = self.widgets.iter().position(|l| l.entry.id == id) {
            let mut live = self.widgets.remove(pos);
            // Fade and shrink, then destroy (see `tick`).
            let (w, h) = rect_size(&live.screen);
            if let Some((_, v)) = &mut live.window {
                let _ = v.animate_opacity(&self.gpu, 1.0, 0.0, 0.18);
                let _ =
                    v.animate_scale(&self.gpu, (w as f32 / 2.0, h as f32 / 2.0), 1.0, 0.92, 0.2);
            }
            self.dying
                .push((live, Instant::now() + Duration::from_millis(220)));
        }
        let _ = std::fs::remove_file(storage_path(id));
        self.update_routing();
        self.update_plan();
    }

    /// Moves a layout entry (from edit mode) without touching its window.
    fn set_entry(&mut self, id: &str, monitor: &str, (x, y, w, h): crate::edit::Cells) {
        if let Some(e) = self.layout.instances.iter_mut().find(|i| i.id == id) {
            (e.x, e.y, e.w, e.h) = (x, y, w, h);
            e.monitor = monitor.into();
        }
        if let Some(l) = self.widgets.iter_mut().find(|l| l.entry.id == id) {
            (l.entry.x, l.entry.y, l.entry.w, l.entry.h) = (x, y, w, h);
            l.entry.monitor = monitor.into();
        }
    }

    /// Animates a widget window from `from` to its layout position.
    fn settle(&mut self, id: &str, from: RECT) {
        let grid = self.layout.grid;
        let monitors = self.monitors.clone();
        let Some(live) = self.widgets.iter_mut().find(|l| l.entry.id == id) else {
            return;
        };
        let Some(m) = monitors::resolve(&monitors, &live.entry.monitor) else {
            return;
        };
        let g = Geometry::for_monitor(&grid, m);
        let (x, y, w, h) = g.clamp(live.entry.x, live.entry.y, live.entry.w, live.entry.h);
        live.scale = g.scale;
        live.anim = Some(RectAnim {
            from,
            to: g.rect(x, y, w, h),
            start: Instant::now(),
            secs: 0.24,
        });
    }

    fn monitor_name(&self, name: &str) -> String {
        match monitors::resolve(&self.monitors, name) {
            Some(m) if !m.primary => m.device.clone(),
            _ => "primary".into(),
        }
    }

    fn edit_input(&mut self, input: crate::edit::Input) {
        let items = self.edit_items();
        let Some(edit) = self.edit.as_mut() else {
            return;
        };
        for action in edit.input(input, &items) {
            self.edit_action(action);
        }
    }

    fn edit_action(&mut self, action: crate::edit::Action) {
        use crate::edit::Action;
        match action {
            Action::Preview { id, rect } => {
                let layer = self.layer;
                if let Some(live) = self.widgets.iter_mut().find(|l| l.entry.id == id) {
                    live.anim = None;
                    apply_rect(layer.as_ref(), live, rect);
                }
            }
            Action::Commit {
                id,
                monitor,
                cells,
                from,
            } => {
                self.set_entry(&id, &monitor, cells);
                self.save_layout();
                self.settle(&id, from);
                self.relayout();
            }
            Action::Cancel { id, from } => self.settle(&id, from),
            Action::Remove { id } => self.remove_instance(&id),
            Action::Settings { id } => {
                self.close_edit();
                crate::open_panel(Some(&id));
            }
            Action::Add {
                package,
                widget,
                size,
                at,
            } => self.add_instance_at(&package, &widget, Some(size), at),
            Action::Close => self.close_edit(),
        }
    }

    /// The sheet's widgets: packs in the order arranged in the control panel
    /// (hidden ones left out), with the favourites starred there.
    fn gallery(&self) -> Vec<crate::edit::GalleryItem> {
        let prefs = vitrine_widgets::gallery::Prefs::load(&paths::gallery_path());
        let installed: Vec<&str> = self
            .packages
            .iter()
            .map(|p| p.manifest.id.as_str())
            .collect();
        let cells = |a: [u32; 2]| (a[0] as i32, a[1] as i32);
        prefs
            .visible(&installed)
            .iter()
            .filter_map(|id| self.packages.iter().find(|p| p.manifest.id == *id))
            .flat_map(|p| {
                let prefs = &prefs;
                p.manifest
                    .widgets
                    .iter()
                    .map(move |w| crate::edit::GalleryItem {
                        package: p.manifest.id.clone(),
                        pack_name: p.manifest.name.clone(),
                        widget: w.id.clone(),
                        name: w.name.clone(),
                        description: w.description.clone(),
                        size: cells(w.size.default),
                        min: cells(w.size.min),
                        max: cells(w.size.max),
                        variants: w.variants.iter().map(|v| cells(*v)).collect(),
                        favourite: prefs.is_favourite(&p.manifest.id, &w.id),
                        dir: p.dir.clone(),
                        preview: w.preview.clone(),
                    })
            })
            .collect()
    }

    fn toggle_edit(&mut self) {
        if let Some(mut edit) = self.edit.take() {
            self.gallery_tab = edit.tab();
            edit.begin_close(&self.gpu);
            self.edit_closing = Some((edit, Instant::now() + Duration::from_millis(200)));
            if let Some(peek) = self.peek.take() {
                peek.restore();
            }
            self.save_layout();
        } else {
            self.edit_closing = None;
            let geometries: Vec<(String, Geometry, RECT)> = self
                .monitors
                .iter()
                .map(|m| {
                    let name = if m.primary {
                        "primary".to_string()
                    } else {
                        m.device.clone()
                    };
                    (name, Geometry::for_monitor(&self.layout.grid, m), m.rect)
                })
                .collect();
            self.peek = Some(crate::peek::Peek::show_desktop());
            let tab = self.gallery_tab.clone();
            match EditMode::open(&self.gpu, self.hinst, geometries, self.gallery(), tab) {
                Ok(mut e) => {
                    for (key, (w, h, bgra)) in &self.sheet_previews {
                        e.add_preview(key.clone(), *w, *h, bgra.clone());
                    }
                    self.edit = Some(e);
                }
                Err(e) => {
                    log::error!("edit mode: {e}");
                    if let Some(peek) = self.peek.take() {
                        peek.restore();
                    }
                }
            }
        }
        self.update_routing();
    }

    /// Opens edit mode with the widget gallery showing.
    pub(crate) fn open_gallery(&mut self) {
        if self.edit.is_none() {
            self.toggle_edit();
        }
        if let Some(e) = &mut self.edit {
            e.open_gallery();
        }
    }

    pub(crate) fn edit_items(&self) -> Vec<crate::edit::Item> {
        self.layout
            .instances
            .iter()
            .map(|e| {
                let manifest = self.package(&e.package).and_then(|p| p.widget(&e.widget));
                crate::edit::Item {
                    id: e.id.clone(),
                    name: manifest
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| e.widget.clone()),
                    monitor: self.monitor_name(&e.monitor),
                    rect: (e.x, e.y, e.w, e.h),
                    min: manifest
                        .map(|m| (m.size.min[0] as i32, m.size.min[1] as i32))
                        .unwrap_or((1, 1)),
                    max: manifest
                        .map(|m| (m.size.max[0] as i32, m.size.max[1] as i32))
                        .unwrap_or((16, 16)),
                }
            })
            .collect()
    }

    pub(crate) fn close_edit(&mut self) {
        if self.edit.is_some() {
            self.toggle_edit();
        }
    }
}

// ── pure helpers (menus, commands, pause) ────────────────────────────

/// Errors after which the graphics devices must be recreated.
fn is_device_lost(e: &windows::core::Error) -> bool {
    // D2DERR_RECREATE_TARGET, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET
    matches!(e.code().0 as u32, 0x8899_000C | 0x887A_0005 | 0x887A_0007)
}

/// Pausing: the session is locked, the display is off, a full-screen app runs,
/// or the user paused from the tray.
fn is_paused(locked: bool, display_off: bool, fullscreen: bool, user_paused: bool) -> bool {
    locked || display_off || fullscreen || user_paused
}

/// `QUERY_USER_NOTIFICATION_STATE`: 2 = busy (full-screen app), 3 = D3D full
/// screen, 4 = presentation mode.
fn is_fullscreen_state(state: i32) -> bool {
    matches!(state, 2..=4)
}

/// Collector interval multiplier: slower in battery saver, or on battery when
/// the user asked for it (`on_battery` is only queried then).
fn interval_multiplier(
    battery_saver: bool,
    pause_on_battery_saver: bool,
    on_battery: impl FnOnce() -> bool,
) -> f32 {
    if battery_saver || (pause_on_battery_saver && on_battery()) {
        2.0
    } else {
        1.0
    }
}

/// `NIN_SELECT` (mouse) and `NIN_KEYSELECT` (keyboard) with NOTIFYICON_VERSION_4.
const NIN_SELECT: u32 = WM_USER;
const NIN_KEYSELECT: u32 = WM_USER + 1;

/// Tray callbacks that open the menu. A left click also delivers
/// `WM_LBUTTONUP` before `NIN_SELECT`: reacting to both opened the menu twice,
/// so the second copy popped up right after an item was chosen.
fn tray_opens_menu(event: u32) -> bool {
    matches!(event, WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT)
}

/// Discards tray notifications queued while a tray menu was open.
fn drop_queued_tray_events() {
    INBOX.with_borrow_mut(|q| q.retain(|m| !matches!(m, HostMsg::Tray(..))));
}

/// NOTIFYICON_VERSION_4: event in LOWORD(lParam), anchor point in wParam.
fn decode_tray(wparam: WPARAM, lparam: LPARAM) -> (u32, POINT) {
    let event = (lparam.0 & 0xFFFF) as u32;
    let pt = POINT {
        x: (wparam.0 & 0xFFFF) as i16 as i32,
        y: ((wparam.0 >> 16) & 0xFFFF) as i16 as i32,
    };
    (event, pt)
}

/// What a menu/command id means (see the `Runtime::CMD_*` ids).
#[derive(Clone, Copy, Debug, PartialEq)]
enum MenuCommand {
    Edit,
    Pause,
    Autostart,
    Folder,
    Quit,
    Panel,
    Remove,
    Site,
    Gallery,
    /// The n-th widget of the "Quick add" submenu.
    Add(u32),
    Unknown,
}

impl MenuCommand {
    fn decode(cmd: u32) -> MenuCommand {
        match cmd {
            Runtime::CMD_EDIT => MenuCommand::Edit,
            Runtime::CMD_PAUSE => MenuCommand::Pause,
            Runtime::CMD_AUTOSTART => MenuCommand::Autostart,
            Runtime::CMD_FOLDER => MenuCommand::Folder,
            Runtime::CMD_QUIT => MenuCommand::Quit,
            Runtime::CMD_PANEL => MenuCommand::Panel,
            Runtime::CMD_REMOVE => MenuCommand::Remove,
            Runtime::CMD_SITE => MenuCommand::Site,
            Runtime::CMD_GALLERY => MenuCommand::Gallery,
            n if n >= Runtime::CMD_ADD => MenuCommand::Add(n - Runtime::CMD_ADD),
            _ => MenuCommand::Unknown,
        }
    }
}

/// The "Quick add" submenu: every widget of every package, packages separated.
fn add_menu(packages: &[InstalledPackage]) -> Item {
    let mut items = Vec::new();
    let mut n = 0;
    for p in packages {
        for w in &p.manifest.widgets {
            items.push(Item::action(Runtime::CMD_ADD + n, w.name.clone()));
            n += 1;
        }
        items.push(Item::Separator);
    }
    items.pop();
    if items.is_empty() {
        items.push(Item::disabled(t("menu.no_packages")));
    }
    Item::Sub {
        label: t("menu.quick_add"),
        items,
    }
}

/// `(package id, widget id)` of the n-th "Quick add" entry.
fn nth_widget(packages: &[InstalledPackage], n: u32) -> Option<(String, String)> {
    packages
        .iter()
        .flat_map(|p| {
            p.manifest
                .widgets
                .iter()
                .map(move |w| (p.manifest.id.clone(), w.id.clone()))
        })
        .nth(n as usize)
}

fn tray_items(
    packages: &[InstalledPackage],
    editing: bool,
    user_paused: bool,
    autostart: bool,
) -> Vec<Item> {
    vec![
        Item::action(Runtime::CMD_GALLERY, t("menu.add_widgets")),
        add_menu(packages),
        Item::check(Runtime::CMD_EDIT, t("menu.edit_layout"), editing),
        Item::action(Runtime::CMD_PANEL, t("menu.settings")),
        Item::Separator,
        Item::check(Runtime::CMD_PAUSE, t("menu.pause"), user_paused),
        Item::check(Runtime::CMD_AUTOSTART, t("menu.autostart"), autostart),
        Item::action(Runtime::CMD_FOLDER, t("menu.data_folder")),
        Item::action(Runtime::CMD_SITE, t("menu.get_more")),
        Item::Separator,
        Item::action(Runtime::CMD_QUIT, t("menu.quit")),
    ]
}

/// Icon and presentation of each menu command (Segoe Fluent Icons).
fn menu_decor(cmd: u32) -> crate::flyout::Decor {
    use crate::flyout::Decor;
    let icon = |c: char| Decor {
        icon: Some(c),
        toggle: false,
    };
    let toggle = |c: char| Decor {
        icon: Some(c),
        toggle: true,
    };
    if cmd == crate::flyout::SUBMENU {
        return icon('\u{E71D}');
    }
    match MenuCommand::decode(cmd) {
        MenuCommand::Gallery => icon('\u{E710}'),
        MenuCommand::Edit => icon('\u{E70F}'),
        MenuCommand::Panel => icon('\u{E713}'),
        MenuCommand::Pause => toggle('\u{E769}'),
        MenuCommand::Autostart => toggle('\u{E7E8}'),
        MenuCommand::Folder => icon('\u{E8B7}'),
        MenuCommand::Site => icon('\u{E719}'),
        MenuCommand::Quit => icon('\u{E711}'),
        MenuCommand::Remove => icon('\u{E74D}'),
        MenuCommand::Add(_) | MenuCommand::Unknown => Decor::default(),
    }
}

fn widget_items() -> Vec<Item> {
    vec![
        Item::action(Runtime::CMD_PANEL, t("menu.widget_settings")),
        Item::action(Runtime::CMD_EDIT, t("menu.edit_layout")),
        Item::Separator,
        Item::action(Runtime::CMD_REMOVE, t("menu.remove_widget")),
    ]
}

// ── icon geometry poller ──────────────────────────────────────────────

/// Keeps `RoutingState::icons` current while the pointer is over the desktop.
fn start_icon_poller(routing: Arc<RwLock<RoutingState>>) {
    let _ = std::thread::Builder::new()
        .name("vitrine-icons".into())
        .spawn(move || unsafe {
            use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
            use windows::Win32::UI::WindowsAndMessaging::{
                FindWindowExW, FindWindowW, GetCursorPos, WindowFromPoint,
            };
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut view = None;
            let mut last = Instant::now() - Duration::from_secs(60);
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if routing.read().map(|r| r.targets.is_empty()).unwrap_or(true) {
                    continue;
                }
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let class = vitrine_desktop::util::class_name(WindowFromPoint(pt));
                let on_desktop = matches!(
                    class.as_str(),
                    "SysListView32" | "SHELLDLL_DefView" | "WorkerW" | "Progman"
                );
                // Fresh while the pointer is over the desktop, occasionally otherwise.
                let due = if on_desktop {
                    Duration::from_millis(1500)
                } else {
                    Duration::from_secs(30)
                };
                if last.elapsed() < due {
                    continue;
                }
                if view.is_none() {
                    view = vitrine_desktop::icons::desktop_folder_view().ok();
                }
                let Some(v) = &view else { continue };
                let progman = FindWindowW(w!("Progman"), None).unwrap_or_default();
                let def_view = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None)
                    .unwrap_or_default();
                let list = FindWindowExW(Some(def_view), None, w!("SysListView32"), None)
                    .unwrap_or_default();
                match vitrine_desktop::icons::read_icon_map(v, list) {
                    Ok(map) => {
                        if let Ok(mut r) = routing.write() {
                            r.icons = map;
                        }
                    }
                    Err(_) => view = None, // Explorer restarted: reconnect next time
                }
                last = Instant::now();
            }
        });
}

// ── window procedures and entry point ─────────────────────────────────

unsafe extern "system" fn host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let (taskbar_created, reload, command) = MESSAGES.with_borrow(|m| *m);
    if msg != 0 && msg == command {
        push(HostMsg::Command(wparam.0 as u32));
        return LRESULT(0);
    }
    if msg != 0 && msg == taskbar_created {
        push(HostMsg::TaskbarCreated);
        return LRESULT(0);
    }
    if msg != 0 && msg == reload {
        push(HostMsg::Reload);
        return LRESULT(0);
    }
    match msg {
        WM_VITRINE_POINTER => push(HostMsg::Pointer(PointerEvent::decode(wparam, lparam))),
        WM_APP_TRAY => {
            let (event, pt) = decode_tray(wparam, lparam);
            push(HostMsg::Tray(event, pt));
        }
        WM_TIMER => push(HostMsg::Timer(wparam.0)),
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_EDIT => push(HostMsg::Command(Runtime::CMD_EDIT)),
        WM_DISPLAYCHANGE | WM_DPICHANGED => push(HostMsg::DisplayChanged),
        WM_SETTINGCHANGE => {
            if wparam.0 as u32 == SPI_SETWORKAREA.0 {
                push(HostMsg::DisplayChanged);
            } else if wparam.0 as u32 == SPI_SETDESKWALLPAPER.0 {
                push(HostMsg::WallpaperChanged);
            } else if lparam.0 != 0 {
                let area =
                    unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.unwrap_or_default();
                if area == "ImmersiveColorSet" {
                    push(HostMsg::AppearanceChanged);
                }
            }
        }
        WM_WTSSESSION_CHANGE => match wparam.0 as u32 {
            WTS_SESSION_LOCK => push(HostMsg::SessionLocked(true)),
            WTS_SESSION_UNLOCK => push(HostMsg::SessionLocked(false)),
            _ => {}
        },
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_POWERSETTINGCHANGE => {
            let setting = unsafe {
                &*(lparam.0 as *const windows::Win32::System::Power::POWERBROADCAST_SETTING)
            };
            if setting.PowerSetting
                == windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE
            {
                push(HostMsg::DisplayOn(setting.Data[0] != 0));
            }
            return LRESULT(1);
        }
        WM_APP_WAKE => {}
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

unsafe extern "system" fn widget_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

thread_local! {
    pub(crate) static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

pub fn run() -> Result<(), String> {
    unsafe {
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|e| e.to_string())?;
        let hinst: HINSTANCE = GetModuleHandleW(None).map_err(|e| e.to_string())?.into();
        MESSAGES.with_borrow_mut(|m| {
            *m = (
                RegisterWindowMessageW(w!("TaskbarCreated")),
                RegisterWindowMessageW(RELOAD_MESSAGE),
                RegisterWindowMessageW(COMMAND_MESSAGE),
            )
        });
        window::register_class(hinst, HOST_CLASS, host_proc).map_err(|e| e.to_string())?;
        window::register_class(hinst, WIDGET_CLASS, widget_proc).map_err(|e| e.to_string())?;
        crate::edit::register(hinst).map_err(|e| e.to_string())?;

        // A hidden top-level window (not message-only: it must receive broadcasts).
        let host = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            HOST_CLASS,
            w!("Vitrine"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
        .map_err(|e| e.to_string())?;
        let _ = WTSRegisterSessionNotification(host, NOTIFY_FOR_THIS_SESSION);
        let _ = windows::Win32::System::Power::RegisterPowerSettingNotification(
            windows::Win32::Foundation::HANDLE(host.0),
            &windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        );
        // The process is a low-priority background app: let Windows schedule it efficiently.
        crate::power::enable_eco_qos();
        shellapi::set_menu_theme(vitrine_script::appearance::is_dark());

        let mut rt = Runtime::new(hinst, host)?;
        rt.install_bundled();
        input::start(rt.routing.clone(), host);
        start_icon_poller(rt.routing.clone());
        rt.tray = Some(Tray::add(host, WM_APP_TRAY, "Vitrine"));
        rt.reload();
        rt.attach();
        rt.check_power();
        register_hotkey(host, &rt.config.edit_hotkey);
        SetTimer(Some(host), TIMER_POWER, 5000, None);
        if DEV_DIR.get().is_some() {
            SetTimer(Some(host), TIMER_DEV, 700, None);
        }
        RUNTIME.with_borrow_mut(|r| *r = Some(rt));

        let mut msg = MSG::default();
        'outer: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let timeout = RUNTIME.with_borrow_mut(|rt| rt.as_mut().map(|r| r.tick()).unwrap_or(0));
            if INBOX.with_borrow(|q| !q.is_empty()) {
                continue;
            }
            MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }

        // Release windows and COM objects while COM is still initialized.
        RUNTIME.with_borrow_mut(|r| {
            if let Some(mut rt) = r.take() {
                rt.edit = None;
                if let Some(peek) = rt.peek.take() {
                    peek.restore();
                }
                rt.detach();
            }
        });
        let _ = DestroyWindow(host);
        CoUninitialize();
    }
    Ok(())
}

/// Parses `Ctrl+Alt+V`-style shortcuts and registers the edit-mode hotkey.
fn register_hotkey(host: HWND, spec: &str) {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let Some((mods, key)) = parse_hotkey(spec) else {
        log::warn!("invalid edit hotkey `{spec}`");
        return;
    };
    if let Err(e) = unsafe {
        RegisterHotKey(
            Some(host),
            HOTKEY_EDIT,
            HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT,
            key,
        )
    } {
        log::warn!("edit hotkey `{spec}` unavailable: {e}");
    }
}

/// `(MOD_* flags, virtual key)` for strings like `Ctrl+Alt+V` or `Win+Shift+F9`.
pub fn parse_hotkey(spec: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut key = None;
    for part in spec.split('+').map(|p| p.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "ctrl" | "control" => mods |= 0x2,
            "alt" => mods |= 0x1,
            "shift" => mods |= 0x4,
            "win" => mods |= 0x8,
            p if p.len() == 1 && p.as_bytes()[0].is_ascii_alphanumeric() => {
                key = Some(p.to_ascii_uppercase().as_bytes()[0] as u32)
            }
            p if p.starts_with('f')
                && p[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) =>
            {
                key = Some(0x6F + p[1..].parse::<u32>().unwrap())
            }
            _ => return None,
        }
    }
    (mods != 0).then_some(())?;
    key.map(|k| (mods, k))
}

/// Runs a command in the running instance (see `COMMAND_MESSAGE`).
pub fn send_command(cmd: u32) -> bool {
    unsafe {
        let Ok(host) = FindWindowW(HOST_CLASS, None) else {
            return false;
        };
        let msg = RegisterWindowMessageW(COMMAND_MESSAGE);
        PostMessageW(Some(host), msg, WPARAM(cmd as usize), LPARAM(0)).is_ok()
    }
}

/// Asks a running Vitrine to reload packages, layout and settings.
pub fn notify_reload() -> bool {
    unsafe {
        let Ok(host) = FindWindowW(HOST_CLASS, None) else {
            return false;
        };
        let msg = RegisterWindowMessageW(RELOAD_MESSAGE);
        PostMessageW(Some(host), msg, WPARAM(0), LPARAM(0)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vitrine_widgets::manifest::PackageManifest;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn pkg(id: &str, widgets: &[(&str, &str)]) -> InstalledPackage {
        let widgets: Vec<Value> = widgets
            .iter()
            .map(|(id, name)| serde_json::json!({ "id": id, "name": name, "entry": "index.js" }))
            .collect();
        let json =
            serde_json::json!({ "id": id, "name": id, "version": "2.0.0", "widgets": widgets });
        InstalledPackage {
            manifest: PackageManifest::parse(&json.to_string()).unwrap(),
            dir: PathBuf::new(),
        }
    }

    fn action(item: &Item) -> (u32, &str, bool, bool) {
        match item {
            Item::Action {
                id,
                label,
                checked,
                enabled,
            } => (*id, label.as_str(), *checked, *enabled),
            other => panic!("not an action: {other:?}"),
        }
    }

    fn sub(item: &Item) -> (&str, &[Item]) {
        match item {
            Item::Sub { label, items } => (label.as_str(), items.as_slice()),
            other => panic!("not a submenu: {other:?}"),
        }
    }

    // ── animation ──

    #[test]
    fn ease_out_curve() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert_eq!(ease_out(0.5), 0.875);
        // Clamped outside 0..1.
        assert_eq!(ease_out(-3.0), 0.0);
        assert_eq!(ease_out(7.0), 1.0);
        // Monotonic and ahead of linear.
        let mut last = 0.0;
        for i in 1..=100 {
            let t = i as f32 / 100.0;
            let v = ease_out(t);
            assert!(v >= last && v >= t - 1e-6, "t={t}");
            last = v;
        }
    }

    #[test]
    fn lerp_rect_endpoints_and_midpoint() {
        let a = rect(0, 0, 100, 50);
        let b = rect(200, -100, 400, 250);
        assert_eq!(lerp_rect(a, b, 0.0), a);
        assert_eq!(lerp_rect(a, b, 1.0), b);
        assert_eq!(lerp_rect(a, b, 0.5), rect(100, -50, 250, 150));
        // Rounds to the nearest pixel.
        assert_eq!(
            lerp_rect(rect(0, 0, 0, 0), rect(3, -3, 1, -1), 0.5),
            rect(2, -2, 1, -1)
        );
        assert_eq!(lerp_rect(a, a, 0.37), a);
    }

    // ── pause decisions ──

    #[test]
    fn pause_when_any_reason_holds() {
        assert!(!is_paused(false, false, false, false));
        for i in 1..16u8 {
            let f = |bit: u8| i & (1 << bit) != 0;
            assert!(is_paused(f(0), f(1), f(2), f(3)), "{i:04b}");
        }
    }

    #[test]
    fn fullscreen_states() {
        let full: Vec<i32> = (0..8).filter(|s| is_fullscreen_state(*s)).collect();
        assert_eq!(full, vec![2, 3, 4]);
        // The fallback used when the query fails (QUNS_ACCEPTS_NOTIFICATIONS) is not full screen.
        assert!(!is_fullscreen_state(5));
    }

    #[test]
    fn battery_multiplier() {
        assert_eq!(interval_multiplier(false, false, || true), 1.0);
        assert_eq!(interval_multiplier(false, true, || false), 1.0);
        assert_eq!(interval_multiplier(false, true, || true), 2.0);
        assert_eq!(interval_multiplier(true, false, || false), 2.0);
        // The battery is only queried when it matters.
        assert_eq!(interval_multiplier(false, false, || panic!("queried")), 1.0);
        assert_eq!(interval_multiplier(true, true, || panic!("queried")), 2.0);
    }

    // ── tray callback ──

    #[test]
    fn tray_events_that_open_the_menu() {
        assert!(tray_opens_menu(WM_CONTEXTMENU));
        assert!(tray_opens_menu(WM_USER)); // NIN_SELECT
        assert!(tray_opens_menu(WM_USER + 1)); // NIN_KEYSELECT
        // A left click sends WM_LBUTTONUP and then NIN_SELECT: only one opens.
        for ev in [
            WM_MOUSEMOVE,
            WM_LBUTTONDOWN,
            WM_LBUTTONUP,
            WM_RBUTTONUP,
            WM_USER + 2,
        ] {
            assert!(!tray_opens_menu(ev), "{ev:#x}");
        }
    }

    #[test]
    fn tray_events_queued_during_the_menu_are_dropped() {
        INBOX.with_borrow_mut(|q| q.clear());
        push(HostMsg::Tray(WM_LBUTTONUP, POINT::default()));
        push(HostMsg::Timer(7));
        push(HostMsg::Tray(WM_USER, POINT::default()));
        drop_queued_tray_events();
        let left: Vec<HostMsg> = INBOX.with_borrow_mut(|q| q.drain(..).collect());
        assert!(matches!(left.as_slice(), [HostMsg::Timer(7)]), "{left:?}");
    }

    #[test]
    fn tray_callback_decoding() {
        // Anchor (-5, 1079) in wParam; icon id in HIWORD(lParam) is ignored.
        let wp = WPARAM(((1079usize) << 16) | (-5i16 as u16 as usize));
        let lp = LPARAM(((1isize) << 16) | WM_CONTEXTMENU as isize);
        let (ev, pt) = decode_tray(wp, lp);
        assert_eq!(ev, WM_CONTEXTMENU);
        assert_eq!((pt.x, pt.y), (-5, 1079));
        let wp = WPARAM(((-1440i16 as u16 as usize) << 16) | 3840);
        let (_, pt) = decode_tray(wp, LPARAM(WM_LBUTTONUP as isize));
        assert_eq!((pt.x, pt.y), (3840, -1440));
    }

    // ── command ids ──

    #[test]
    fn command_ids_decode() {
        use MenuCommand::*;
        let table = [
            (Runtime::CMD_EDIT, Edit),
            (Runtime::CMD_PAUSE, Pause),
            (Runtime::CMD_AUTOSTART, Autostart),
            (Runtime::CMD_FOLDER, Folder),
            (Runtime::CMD_QUIT, Quit),
            (Runtime::CMD_PANEL, Panel),
            (Runtime::CMD_REMOVE, Remove),
            (Runtime::CMD_SITE, Site),
            (Runtime::CMD_GALLERY, Gallery),
            (1000, Add(0)),
            (1007, Add(7)),
            (u32::MAX, Add(u32::MAX - 1000)),
            (0, Unknown),
            (10, Unknown),
            (999, Unknown),
        ];
        for (id, cmd) in table {
            assert_eq!(MenuCommand::decode(id), cmd, "id {id}");
        }
    }

    #[test]
    fn command_ids_are_stable() {
        // `vitrine --edit/--gallery/--quit` post these to a running instance,
        // possibly of another build: they must not change.
        assert_eq!(Runtime::CMD_EDIT, 1);
        assert_eq!(Runtime::CMD_QUIT, 5);
        assert_eq!(Runtime::CMD_GALLERY, 9);
        assert_eq!(Runtime::CMD_ADD, 1000);
    }

    // ── menus ──

    #[test]
    fn quick_add_without_packages() {
        let menu = add_menu(&[]);
        let (label, items) = sub(&menu);
        assert_eq!(label, "Quick add");
        assert_eq!(items.len(), 1);
        assert_eq!(
            action(&items[0]),
            (0, "No widget packages installed", false, false)
        );
        // A package without widgets is the same as none.
        let empty = [pkg("dev.empty", &[])];
        assert_eq!(sub(&add_menu(&empty)).1.len(), 1);
        assert_eq!(nth_widget(&empty, 0), None);
    }

    #[test]
    fn quick_add_lists_every_widget() {
        let packages = [
            pkg("dev.a", &[("clock", "Clock"), ("date", "Date")]),
            pkg("dev.b", &[("cpu", "CPU")]),
        ];
        let menu = add_menu(&packages);
        let (_, items) = sub(&menu);
        assert_eq!(items.len(), 4);
        assert_eq!(action(&items[0]), (1000, "Clock", false, true));
        assert_eq!(action(&items[1]), (1001, "Date", false, true));
        assert_eq!(items[2], Item::Separator);
        assert_eq!(action(&items[3]), (1002, "CPU", false, true));
        // No trailing separator.
        assert_ne!(items.last(), Some(&Item::Separator));

        // Every id dispatches to the widget it shows.
        let ids = |p: &str, w: &str| Some((p.to_string(), w.to_string()));
        for (item, want) in [
            (&items[0], ids("dev.a", "clock")),
            (&items[1], ids("dev.a", "date")),
            (&items[3], ids("dev.b", "cpu")),
        ] {
            let MenuCommand::Add(n) = MenuCommand::decode(action(item).0) else {
                panic!("not an add command");
            };
            assert_eq!(nth_widget(&packages, n), want);
        }
        assert_eq!(nth_widget(&packages, 3), None);
    }

    #[test]
    fn tray_menu_structure() {
        let packages = [pkg("dev.a", &[("clock", "Clock")])];
        let items = tray_items(&packages, false, false, false);
        assert_eq!(items.len(), 11);
        assert_eq!(
            action(&items[0]),
            (Runtime::CMD_GALLERY, "Add widgets…", false, true)
        );
        assert_eq!(sub(&items[1]).0, "Quick add");
        assert_eq!(
            action(&items[2]),
            (Runtime::CMD_EDIT, "Edit layout", false, true)
        );
        assert_eq!(
            action(&items[3]),
            (Runtime::CMD_PANEL, "Settings…", false, true)
        );
        assert_eq!(items[4], Item::Separator);
        assert_eq!(
            action(&items[5]),
            (Runtime::CMD_PAUSE, "Pause widgets", false, true)
        );
        assert_eq!(
            action(&items[6]),
            (Runtime::CMD_AUTOSTART, "Start with Windows", false, true)
        );
        assert_eq!(
            action(&items[7]),
            (Runtime::CMD_FOLDER, "Open data folder", false, true)
        );
        assert_eq!(
            action(&items[8]),
            (Runtime::CMD_SITE, "Get more widgets", false, true)
        );
        assert_eq!(items[9], Item::Separator);
        assert_eq!(
            action(&items[10]),
            (Runtime::CMD_QUIT, "Quit Vitrine", false, true)
        );
    }

    #[test]
    fn tray_menu_check_marks_follow_state() {
        for (editing, paused, autostart) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let items = tray_items(&[], editing, paused, autostart);
            assert_eq!(action(&items[2]).2, editing);
            assert_eq!(action(&items[5]).2, paused);
            assert_eq!(action(&items[6]).2, autostart);
            // Nothing else is ever checked.
            for i in [0, 3, 7, 8, 10] {
                assert!(!action(&items[i]).2);
            }
        }
    }

    #[test]
    fn every_menu_id_dispatches() {
        let packages = [pkg("dev.a", &[("clock", "Clock")])];
        let mut items = tray_items(&packages, false, false, false);
        items.extend(widget_items());
        fn walk(items: &[Item], out: &mut Vec<u32>) {
            for i in items {
                match i {
                    Item::Action {
                        id, enabled: true, ..
                    } => out.push(*id),
                    Item::Sub { items, .. } => walk(items, out),
                    _ => {}
                }
            }
        }
        let mut ids = Vec::new();
        walk(&items, &mut ids);
        assert_eq!(ids.len(), 8 + 1 + 3);
        for id in ids {
            assert_ne!(MenuCommand::decode(id), MenuCommand::Unknown, "id {id}");
        }
    }

    #[test]
    fn widget_menu_structure() {
        let items = widget_items();
        assert_eq!(items.len(), 4);
        assert_eq!(
            action(&items[0]),
            (Runtime::CMD_PANEL, "Widget settings…", false, true)
        );
        assert_eq!(
            action(&items[1]),
            (Runtime::CMD_EDIT, "Edit layout", false, true)
        );
        assert_eq!(items[2], Item::Separator);
        assert_eq!(
            action(&items[3]),
            (Runtime::CMD_REMOVE, "Remove widget", false, true)
        );
    }

    // ── window messages → HostMsg ──

    const TASKBAR: u32 = 0xC100;
    const RELOAD: u32 = 0xC101;
    const COMMAND: u32 = 0xC102;

    /// Feeds one message to the host procedure and returns what it queued.
    fn host(msg: u32, wparam: usize, lparam: isize) -> (LRESULT, Vec<HostMsg>) {
        MESSAGES.with_borrow_mut(|m| *m = (TASKBAR, RELOAD, COMMAND));
        INBOX.with_borrow_mut(|q| q.clear());
        let r = unsafe { host_proc(HWND::default(), msg, WPARAM(wparam), LPARAM(lparam)) };
        (r, INBOX.with_borrow_mut(|q| q.drain(..).collect()))
    }

    fn one(msg: u32, wparam: usize, lparam: isize) -> HostMsg {
        let (r, mut q) = host(msg, wparam, lparam);
        assert_eq!(r, LRESULT(0));
        assert_eq!(q.len(), 1, "{q:?}");
        q.remove(0)
    }

    #[test]
    fn registered_messages() {
        // `send_command` posts the id in wParam.
        assert!(matches!(
            one(COMMAND, Runtime::CMD_GALLERY as usize, 0),
            HostMsg::Command(Runtime::CMD_GALLERY)
        ));
        assert!(matches!(one(COMMAND, 1003, 0), HostMsg::Command(1003)));
        assert!(matches!(one(TASKBAR, 0, 0), HostMsg::TaskbarCreated));
        assert!(matches!(one(RELOAD, 0, 0), HostMsg::Reload));
    }

    #[test]
    fn unregistered_messages_never_match() {
        // Before registration the ids are 0: WM_NULL must not become a command.
        MESSAGES.with_borrow_mut(|m| *m = (0, 0, 0));
        INBOX.with_borrow_mut(|q| q.clear());
        unsafe { host_proc(HWND::default(), WM_NULL, WPARAM(1), LPARAM(0)) };
        assert!(INBOX.with_borrow(|q| q.is_empty()));
    }

    #[test]
    fn hotkey_timer_and_display() {
        assert!(matches!(
            one(WM_HOTKEY, HOTKEY_EDIT as usize, 0),
            HostMsg::Command(Runtime::CMD_EDIT)
        ));
        assert!(matches!(
            one(WM_TIMER, TIMER_POWER, 0),
            HostMsg::Timer(TIMER_POWER)
        ));
        assert!(matches!(
            one(WM_DISPLAYCHANGE, 0, 0),
            HostMsg::DisplayChanged
        ));
        assert!(matches!(one(WM_DPICHANGED, 0, 0), HostMsg::DisplayChanged));
        assert!(matches!(
            one(WM_SETTINGCHANGE, SPI_SETWORKAREA.0 as usize, 0),
            HostMsg::DisplayChanged
        ));
        assert!(matches!(
            one(WM_SETTINGCHANGE, SPI_SETDESKWALLPAPER.0 as usize, 0),
            HostMsg::WallpaperChanged
        ));
        assert!(host(WM_APP_WAKE, 0, 0).1.is_empty());
    }

    #[test]
    fn device_loss_codes() {
        use windows::core::{Error, HRESULT};
        let e = |c: u32| Error::from_hresult(HRESULT(c as i32));
        assert!(is_device_lost(&e(0x8899_000C)));
        assert!(is_device_lost(&e(0x887A_0005)));
        assert!(is_device_lost(&e(0x887A_0007)));
        assert!(!is_device_lost(&e(0x8000_4005)));
    }

    #[test]
    fn theme_change() {
        let area: Vec<u16> = "ImmersiveColorSet\0".encode_utf16().collect();
        assert!(matches!(
            one(WM_SETTINGCHANGE, 0, area.as_ptr() as isize),
            HostMsg::AppearanceChanged
        ));
        let other: Vec<u16> = "Policy\0".encode_utf16().collect();
        let (_, q) = host(WM_SETTINGCHANGE, 0, other.as_ptr() as isize);
        assert!(q.is_empty());
        assert!(host(WM_SETTINGCHANGE, 0, 0).1.is_empty());
    }

    #[test]
    fn session_and_display_power() {
        assert!(matches!(
            one(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 0),
            HostMsg::SessionLocked(true)
        ));
        assert!(matches!(
            one(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0),
            HostMsg::SessionLocked(false)
        ));
        assert!(host(WM_WTSSESSION_CHANGE, 0x1, 0).1.is_empty());

        use windows::Win32::System::Power::POWERBROADCAST_SETTING;
        use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
        for (data, on) in [(0u8, false), (1, true), (2, true)] {
            let setting = POWERBROADCAST_SETTING {
                PowerSetting: GUID_CONSOLE_DISPLAY_STATE,
                DataLength: 1,
                Data: [data],
            };
            let (r, q) = host(
                WM_POWERBROADCAST,
                PBT_POWERSETTINGCHANGE as usize,
                &setting as *const _ as isize,
            );
            assert_eq!(r, LRESULT(1));
            assert!(matches!(q.as_slice(), [HostMsg::DisplayOn(o)] if *o == on));
        }
        // Other power settings are ignored.
        let setting = POWERBROADCAST_SETTING {
            PowerSetting: windows::core::GUID::zeroed(),
            DataLength: 1,
            Data: [0],
        };
        let (r, q) = host(
            WM_POWERBROADCAST,
            PBT_POWERSETTINGCHANGE as usize,
            &setting as *const _ as isize,
        );
        assert_eq!(r, LRESULT(1));
        assert!(q.is_empty());
    }

    #[test]
    fn tray_and_pointer_messages() {
        let wp = ((200usize) << 16) | 100;
        match one(WM_APP_TRAY, wp, WM_CONTEXTMENU as isize) {
            HostMsg::Tray(ev, pt) => {
                assert_eq!(ev, WM_CONTEXTMENU);
                assert_eq!((pt.x, pt.y), (100, 200));
            }
            other => panic!("{other:?}"),
        }
        let ev = PointerEvent {
            kind: PointerKind::RightUp,
            key: 7,
            pt: POINT { x: -10, y: 20 },
            wheel: 0,
        };
        let (w, l) = ev.encode();
        match one(WM_VITRINE_POINTER, w.0, l.0) {
            HostMsg::Pointer(p) => {
                assert_eq!(p.kind, PointerKind::RightUp);
                assert_eq!(p.key, 7);
                assert_eq!((p.pt.x, p.pt.y), (-10, 20));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_hotkeys() {
        assert_eq!(super::parse_hotkey("Ctrl+Alt+V"), Some((0x3, 'V' as u32)));
        assert_eq!(super::parse_hotkey("win + shift + f9"), Some((0xC, 0x78)));
        assert_eq!(super::parse_hotkey("V"), None);
        assert_eq!(super::parse_hotkey("Ctrl+Nope"), None);
    }

    #[test]
    fn parses_more_hotkeys() {
        assert_eq!(parse_hotkey("Control+1"), Some((0x2, '1' as u32)));
        assert_eq!(parse_hotkey("alt+F1"), Some((0x1, 0x70)));
        assert_eq!(parse_hotkey("Ctrl+F24"), Some((0x2, 0x87)));
        assert_eq!(parse_hotkey("Ctrl+F25"), None);
        assert_eq!(parse_hotkey("Ctrl+F0"), None);
        assert_eq!(
            parse_hotkey("Ctrl+Alt+Shift+Win+z"),
            Some((0xF, 'Z' as u32))
        );
        // Modifiers only, or nothing.
        assert_eq!(parse_hotkey("Ctrl+Alt"), None);
        assert_eq!(parse_hotkey(""), None);
        // The last key wins.
        assert_eq!(parse_hotkey("Ctrl+A+B"), Some((0x2, 'B' as u32)));
    }
}
