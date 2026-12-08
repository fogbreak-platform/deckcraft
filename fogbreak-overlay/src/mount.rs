use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use deckcraft_engine::Session;
use deckcraft_geom::Rect as DeckRect;
use deckcraft_model::resolve;
use deckcraft_ui_egui::{ControlRequest, Inbox, InboxEvent, InboxFile, Services, SlideApp};
use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry,
    PanelSlice, ReadbackVerifiedReceipt, SliceApp,
};
use fogbreak_craft_theme::EmbeddedChrome;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::HtmlCanvasElement;

use crate::host_bridge::{
    ActionQueue, ENGINE_ID, HostContext, deliver_save, dispatch_rpc_js, emit_dirty, emit_failed,
    emit_ready, install_host_rpc, js_from_json, json_from_js, listen_open_and_theme,
    process_actions, sleep,
};
use crate::theme;

const PRESENTATION_EXTS: &[&str] = &["deckcraft", "pptx", "potx", "ppsx", "ppt", "pot", "pps", "txt", "md"];
const PICTURE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];
const AUDIO_EXTS: &[&str] = &["wav", "mp3", "m4a", "aac", "flac", "ogg", "opus", "aif", "aiff"];
const VIDEO_EXTS: &[&str] = &["mp4", "m4v", "mov", "webm"];
const LOADING_ID: &str = "fogbreak_loading";

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

thread_local! {
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static WGPU_INIT_BUSY: RefCell<bool> = const { RefCell::new(false) };
    static SHARED_DECK: RefCell<Option<Rc<RefCell<SharedDeckState>>>> = const { RefCell::new(None) };
}

fn normalize_deck_slice(slice: PanelSlice) -> PanelSlice {
    match slice {
        PanelSlice::Full
        | PanelSlice::SlideSorter
        | PanelSlice::Viewport
        | PanelSlice::Inspector
        | PanelSlice::Toolbar => slice,
        _ => PanelSlice::Full,
    }
}

fn query_has(key: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
        .is_some_and(|p| p.has(key))
}

async fn shared_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    while WGPU_INIT_BUSY.with(|b| *b.borrow()) {
        sleep(4).await;
    }
    if let Some(existing) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(existing);
    }
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = true);
    let res = init_wgpu_existing(canvas, webgl_only).await;
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = false);
    if let Ok(ref existing) = res {
        SHARED_WGPU.with(|cell| *cell.borrow_mut() = Some(existing.clone()));
    }
    res
}

async fn init_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    let mut backends = if webgl_only {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    if backends.contains(eframe::wgpu::Backends::BROWSER_WEBGPU) {
        let is_secure = web_sys::window().is_some_and(|w| w.is_secure_context());
        if !is_secure {
            backends.remove(eframe::wgpu::Backends::BROWSER_WEBGPU);
        }
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config(),
        backend_options: eframe::wgpu::BackendOptions::default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: 8192,
        ..base_limits
    }
    .or_worse_values_from(&adapter.limits());
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-deck shared wgpu device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    Ok(eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    })
}

pub struct SharedDeckState {
    pub app: Option<Rc<RefCell<SlideApp>>>,
    pub inbox: Inbox,
    pub registry: MountRegistry,
    pub runners: HashMap<String, eframe::WebRunner>,
    pub canvases: HashMap<String, HtmlCanvasElement>,
    pub contexts: HashMap<String, egui::Context>,
    pub req_tx: Sender<ControlRequest>,
    pub req_rx: Option<Receiver<ControlRequest>>,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
    pub last_dirty: Option<bool>,
    pub revision: u64,
    pub last_verb: String,
    pub initializing: bool,
    pub rpc_installed: bool,
}

impl SharedDeckState {
    fn new(dark: bool) -> Self {
        let (req_tx, req_rx) = channel();
        Self {
            app: None,
            inbox: Inbox::default(),
            registry: MountRegistry::default(),
            runners: HashMap::new(),
            canvases: HashMap::new(),
            contexts: HashMap::new(),
            req_tx,
            req_rx: Some(req_rx),
            actions: ActionQueue::default(),
            dark_state: Arc::new(Mutex::new(dark)),
            last_dirty: None,
            revision: 1,
            last_verb: String::from("init"),
            initializing: false,
            rpc_installed: false,
        }
    }

    fn is_logic_owner(&self, handle_id: &str) -> bool {
        self.registry
            .active_handles()
            .into_iter()
            .find(|r| r.state == MountLifecycleState::Mounted)
            .is_some_and(|r| r.handle_id == handle_id)
    }

    fn bump_revision(&mut self, verb: &str) {
        self.revision = self.revision.saturating_add(1);
        self.last_verb = verb.to_string();
    }
}

fn get_or_create_shared(dark: bool) -> Rc<RefCell<SharedDeckState>> {
    SHARED_DECK.with(|cell| {
        if let Some(existing) = cell.borrow().as_ref() {
            return Rc::clone(existing);
        }
        let created = Rc::new(RefCell::new(SharedDeckState::new(dark)));
        *cell.borrow_mut() = Some(Rc::clone(&created));
        created
    })
}

struct DeckSliceView {
    shared: Rc<RefCell<SharedDeckState>>,
    handle_id: String,
    slice: PanelSlice,
    embedded: bool,
}

impl SliceApp for DeckSliceView {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(self.slice, |r| r.panel_slice)
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        let normalized = normalize_deck_slice(slice);
        self.slice = normalized;
        let _ = self.shared.borrow_mut().registry.set_panel_slice(&self.handle_id, normalized);
    }

    fn embedded_chrome(&self) -> bool {
        self.embedded
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.embedded = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        hit_test_shared(&self.shared, query, self.panel_slice())
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        readback_receipt_shared(&self.shared, verb)
    }
}

fn boxes_intersect(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2].max(0.0);
    let ay1 = a[1] + a[3].max(0.0);
    let bx1 = b[0] + b[2].max(0.0);
    let by1 = b[1] + b[3].max(0.0);
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

pub fn hit_test_shared(
    shared: &Rc<RefCell<SharedDeckState>>,
    query: &HitTestBox,
    default_slice: PanelSlice,
) -> HitTestResult {
    let slice = query.panel_slice.unwrap_or(default_slice);
    let qbox = [query.x, query.y, query.width, query.height];
    let mut hits = Vec::new();
    let app_opt = shared.borrow().app.as_ref().map(Rc::clone);
    if let Some(app_rc) = app_opt
        && let Ok(app) = app_rc.try_borrow()
        && let Some(st) = app.session.active()
    {
        let slide_idx = st.selection.slide;
        if let Some(slide) = st.doc.slides.get(slide_idx) {
            let sw = st.doc.slide_size.width.max(1.0);
            let sh = st.doc.slide_size.height.max(1.0);
            let rctx = resolve::Ctx::for_slide(&st.doc, slide);
            for shape in &slide.shapes {
                let Some(x) = (match &rctx {
                    Some(ctx) => Some(resolve::xfrm(ctx, shape)),
                    None => shape.xfrm,
                }) else {
                    continue;
                };
                if !x.is_finite() {
                    continue;
                }
                let rect = x.affine().transform_rect_bbox(DeckRect::new(0.0, 0.0, x.w, x.h));
                let bounds = [
                    (rect.x0 / sw).clamp(0.0, 1.0) as f32,
                    (rect.y0 / sh).clamp(0.0, 1.0) as f32,
                    (rect.width().max(0.0) / sw).clamp(0.0, 1.0) as f32,
                    (rect.height().max(0.0) / sh).clamp(0.0, 1.0) as f32,
                ];
                if boxes_intersect(bounds, qbox) {
                    let label = if shape.name.trim().is_empty() {
                        shape.kind_name().to_string()
                    } else {
                        shape.name.clone()
                    };
                    hits.push(HitTarget {
                        node_id: format!("slide{slide_idx}:shape:{}", shape.id),
                        kind: shape.kind_name().to_string(),
                        label,
                        bounds_norm: bounds,
                        metadata: json!({
                            "slide": slide_idx,
                            "shapeId": shape.id.0,
                            "hidden": shape.hidden,
                            "locked": shape.locked,
                            "placeholder": shape.is_placeholder(),
                        }),
                    });
                }
            }
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: slice,
        bbox_norm: qbox,
        hits,
    }
}

pub fn readback_receipt_shared(
    shared: &Rc<RefCell<SharedDeckState>>,
    verb: &str,
) -> ReadbackVerifiedReceipt {
    let st = shared.borrow();
    let mut failing = Vec::new();
    let app_opt = st.app.as_ref().map(Rc::clone);
    let rev = st.revision;
    drop(st);
    if let Some(app_rc) = app_opt {
        if let Ok(app) = app_rc.try_borrow() {
            if app.session.active().is_none() {
                failing.push("deckcraft session has no active presentation".to_string());
            }
        } else {
            failing.push("deckcraft app state currently borrowed".to_string());
        }
    } else {
        failing.push("deckcraft app not initialized".to_string());
    }
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision: rev,
        checksum_sha256: None,
    }
}

fn push_inbox(inbox: &Inbox, event: InboxEvent) {
    inbox.lock().unwrap_or_else(|e| e.into_inner()).push(event);
}

fn services(inbox: Inbox, ctx: egui::Context, canvas: HtmlCanvasElement) -> Services {
    let open_inbox = inbox.clone();
    let canvas_w = canvas.clone();
    let canvas_d = canvas;
    Services {
        presenter: None,
        open_async: Some(Box::new(move |purpose: &str, request: u64| {
            let inbox = open_inbox.clone();
            let ctx = ctx.clone();
            let dialog = match purpose {
                "picture" => rfd::AsyncFileDialog::new().add_filter("Pictures", PICTURE_EXTS),
                "audio" => rfd::AsyncFileDialog::new().add_filter("Audio", AUDIO_EXTS),
                "video" => rfd::AsyncFileDialog::new().add_filter("Video", VIDEO_EXTS),
                _ => rfd::AsyncFileDialog::new().add_filter("Presentations", PRESENTATION_EXTS),
            };
            wasm_bindgen_futures::spawn_local(async move {
                let Some(file) = dialog.pick_file().await else {
                    push_inbox(&inbox, InboxEvent::Cancelled { id: request });
                    ctx.request_repaint();
                    return;
                };
                let bytes = file.read().await;
                push_inbox(&inbox, InboxEvent::File(InboxFile { id: request, name: file.file_name(), bytes }));
                ctx.request_repaint();
            });
        })),
        write: Some(Box::new(move |name: &str, bytes: &[u8]| {
            deliver_save(&canvas_w, name, false, bytes);
            Ok(())
        })),
        download: Some(Box::new(move |name: &str, bytes: &[u8]| {
            deliver_save(&canvas_d, name, false, bytes);
        })),
        inbox: Some(inbox),
        ..Default::default()
    }
}

fn init_single_deck_app(
    cc: &eframe::CreationContext<'_>,
    canvas: &HtmlCanvasElement,
    shared: &Rc<RefCell<SharedDeckState>>,
) -> Rc<RefCell<SlideApp>> {
    if let Some(app) = shared.borrow().app.clone() {
        let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        theme::apply_palette(&cc.egui_ctx, dark);
        return app;
    }

    deckcraft_ui_egui::install_ime_pass_hooks(&cc.egui_ctx);
    deckcraft_ui_egui::framework::install_headless(&cc.egui_ctx);

    let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
    let inbox = shared.borrow().inbox.clone();
    let svc = services(inbox, cc.egui_ctx.clone(), canvas.clone());
    let mut app = SlideApp::new(Session::new(), svc);
    if !query_has("blank") {
        let _ = deckcraft_engine::sample::open_sample(&mut app.session);
    } else {
        let _ = app.run("file.new", json!({}));
    }
    if query_has("show") {
        app.start_show(0, false);
    }
    let _ = app.run("view.dark", json!({ "on": dark }));
    theme::apply_palette(&cc.egui_ctx, dark);
    theme::sync_document_theme(dark);
    app.control_rx = shared.borrow_mut().req_rx.take();

    let app_rc = Rc::new(RefCell::new(app));
    shared.borrow_mut().app = Some(Rc::clone(&app_rc));
    app_rc
}

struct WebSliceShell {
    handle_id: String,
    shared: Rc<RefCell<SharedDeckState>>,
    app: Rc<RefCell<SlideApp>>,
    inbox: Inbox,
    canvas: HtmlCanvasElement,
    chrome: EmbeddedChrome,
}

impl WebSliceShell {
    fn render_inspector(app: &mut SlideApp, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Deck Inspector");
            ui.separator();
            if let Some(st) = app.session.active() {
                let slide_idx = st.selection.slide;
                let slide_count = st.doc.slides.len();
                let shape_count = st
                    .doc
                    .slides
                    .get(slide_idx)
                    .map_or(0, |s| s.shapes.len());
                ui.label(format!("Presentation: {}", st.title()));
                ui.label(format!("Slides: {} / {}", slide_idx + 1, slide_count));
                ui.label(format!("Shapes on slide: {shape_count}"));
                ui.label(format!("Selected shapes: {}", st.selection.shapes.len()));
                ui.label(format!("Dirty: {}", st.is_dirty()));
            } else {
                ui.label("No active presentation");
            }
            ui.separator();
            if ui.button("Add Slide").clicked() {
                let _ = app.run("slide.new", json!({}));
            }
        });
    }
}

impl eframe::App for WebSliceShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let is_owner = self.shared.borrow().is_logic_owner(&self.handle_id);
        let dark = *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        let (actions, dark_state) = {
            let st = self.shared.borrow();
            (st.actions.clone(), Arc::clone(&st.dark_state))
        };
        if let Ok(mut app) = self.app.try_borrow_mut() {
            if self.chrome.suppress_native_menus() {
                app.backstage = None;
            }
            if is_owner {
                process_actions(&mut app, ctx, &self.canvas, &actions, &dark_state);
                app.logic(ctx);
                app.close_path(ctx);
                let dirty = app.session.documents().iter().any(|d| d.is_dirty());
                let mut last_dirty = self.shared.borrow().last_dirty;
                emit_dirty(&self.canvas, dirty, &mut last_dirty);
                self.shared.borrow_mut().last_dirty = last_dirty;
            }
        }
        theme::apply_palette(ctx, dark);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if ctx.input(|i| i.focused) {
            let _ = self.shared.borrow_mut().registry.focus_viewport(&self.handle_id);
        }
        if let Ok(mut app) = self.app.try_borrow_mut() {
            for f in std::mem::take(&mut raw.dropped_files) {
                let id = app.begin_external_file("drop");
                let inbox = self.inbox.clone();
                let ctx = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let name = f
                        .path()
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "dropped".into());
                    match f.bytes_async().await {
                        Ok(bytes) => {
                            push_inbox(&inbox, InboxEvent::File(InboxFile { id, name, bytes }));
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            log::error!("couldn't read dropped file {name}: {e}");
                            push_inbox(&inbox, InboxEvent::Cancelled { id });
                            ctx.request_repaint();
                        }
                    }
                });
            }
            app.raw_input_hook(ctx, raw);
            app.before_input(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let dark = *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        let slice = self
            .shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        if let Ok(mut app) = self.app.try_borrow_mut() {
            match slice {
                PanelSlice::Full => app.ui(ui),
                PanelSlice::SlideSorter => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        deckcraft_ui_egui::sorter::show(&mut app, ui);
                    });
                }
                PanelSlice::Viewport => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        deckcraft_ui_egui::canvas::show(&mut app, ui);
                    });
                }
                PanelSlice::Toolbar => {
                    deckcraft_ui_egui::ribbon::show(&mut app, ui);
                    egui::CentralPanel::default().show(ui, |_ui| {});
                }
                PanelSlice::Inspector => Self::render_inspector(&mut app, ui),
                _ => app.ui(ui),
            }
        }
        theme::apply_palette(ui.ctx(), dark);
    }
}

fn make_host_ctx(
    shared: &Rc<RefCell<SharedDeckState>>,
    canvas: &HtmlCanvasElement,
    ctx: &egui::Context,
) -> HostContext {
    let st = shared.borrow();
    let shared_hit = Rc::clone(shared);
    let shared_rb = Rc::clone(shared);
    HostContext {
        canvas: canvas.clone(),
        ctx: ctx.clone(),
        requests: st.req_tx.clone(),
        actions: st.actions.clone(),
        dark_state: st.dark_state.clone(),
        on_hit_test: Some(Rc::new(move |query| {
            let slice = query.panel_slice.unwrap_or(PanelSlice::Full);
            hit_test_shared(&shared_hit, &query, slice)
        })),
        on_readback: Some(Rc::new(move |verb| readback_receipt_shared(&shared_rb, verb))),
    }
}

async fn start_runner_on_canvas(
    shared: &Rc<RefCell<SharedDeckState>>,
    handle_id: &str,
    canvas: &HtmlCanvasElement,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> Result<(), String> {
    let existing = shared_wgpu_existing(canvas, webgl_only).await?;
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);

    let shared_c = Rc::clone(shared);
    let handle_c = handle_id.to_string();
    let canvas_c = canvas.clone();
    let runner = eframe::WebRunner::new();
    let runner_clone = runner.clone();
    runner
        .start(
            canvas.clone(),
            options,
            Box::new(move |cc| {
                let app = init_single_deck_app(cc, &canvas_c, &shared_c);
                let ctx = cc.egui_ctx.clone();
                let host_ctx = make_host_ctx(&shared_c, &canvas_c, &ctx);
                listen_open_and_theme(&host_ctx);
                let inbox = {
                    let mut st = shared_c.borrow_mut();
                    st.contexts.insert(handle_c.clone(), ctx);
                    st.canvases.insert(handle_c.clone(), canvas_c.clone());
                    if !st.rpc_installed {
                        st.rpc_installed = true;
                        install_host_rpc(&host_ctx);
                    }
                    st.inbox.clone()
                };
                Ok(Box::new(WebSliceShell {
                    handle_id: handle_c,
                    shared: Rc::clone(&shared_c),
                    app,
                    inbox,
                    canvas: canvas_c,
                    chrome,
                }))
            }),
        )
        .await
        .map_err(|e| format!("{e:?}"))?;

    shared
        .borrow_mut()
        .runners
        .insert(handle_id.to_string(), runner_clone);
    Ok(())
}

fn sync_js_handle_fields(obj: &js_sys::Object, shared: &Rc<RefCell<SharedDeckState>>, handle_id: &str) {
    if let Some(rec) = shared.borrow().registry.get(handle_id) {
        let state_str = match rec.state {
            MountLifecycleState::Mounted => "mounted",
            MountLifecycleState::Parked => "parked",
            MountLifecycleState::Disposed => "disposed",
        };
        let _ = js_sys::Reflect::set(obj, &"panelSlice".into(), &rec.panel_slice.as_str().into());
        let _ = js_sys::Reflect::set(obj, &"state".into(), &state_str.into());
    }
}

fn set_handle_fn0(obj: &js_sys::Object, name: &str, f: impl Fn() -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn() -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn1(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn2(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue, JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn3(
    obj: &js_sys::Object,
    name: &str,
    f: impl Fn(JsValue, JsValue, JsValue) -> JsValue + 'static,
) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn build_js_mount_handle(
    shared: Rc<RefCell<SharedDeckState>>,
    handle_id: String,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> JsValue {
    let obj = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&obj, &"handleId".into(), &handle_id.clone().into());
    let _ = js_sys::Reflect::set(&obj, &"engineId".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&obj, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(&obj, &"requiresCoopCoep".into(), &false.into());
    let _ = js_sys::Reflect::set(&obj, &"embeddedChrome".into(), &chrome.enabled.into());
    sync_js_handle_fields(&obj, &shared, &handle_id);

    install_handle_lifecycle(&obj, &shared, &handle_id, chrome, webgl_only);
    install_handle_rpc(&obj, &shared, &handle_id);
    obj.into()
}

fn install_handle_lifecycle(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedDeckState>>,
    handle_id: &str,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "park", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.park(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "resume", move |next_canvas| {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let canvas = next_canvas
                .dyn_into::<HtmlCanvasElement>()
                .ok()
                .or_else(|| s.borrow().canvases.get(&hid).cloned())
                .ok_or_else(|| js_sys::Error::new("missing canvas for resume"))?;
            s.borrow_mut().registry.resume(&hid);
            start_runner_on_canvas(&s, &hid, &canvas, chrome, webgl_only)
                .await
                .map_err(|e| js_sys::Error::new(&e))?;
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn3(obj, "resize", move |w_val, h_val, dpr_val| {
        let w = w_val.as_f64().unwrap_or(0.0) as f32;
        let h = h_val.as_f64().unwrap_or(0.0) as f32;
        let dpr = dpr_val.as_f64().unwrap_or(1.0) as f32;
        let mut st = s.borrow_mut();
        st.registry.resize(&hid, w, h, dpr);
        if let Some(ctx) = st.contexts.get(&hid) {
            ctx.request_repaint();
        }
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "setPanelSlice", move |slice_val| {
        let raw = slice_val.as_string().unwrap_or_default();
        let slice = normalize_deck_slice(PanelSlice::parse(&raw).unwrap_or(PanelSlice::Full));
        {
            let mut st = s.borrow_mut();
            st.registry.set_panel_slice(&hid, slice);
            if let Some(ctx) = st.contexts.get(&hid) {
                ctx.request_repaint();
            }
        }
        sync_js_handle_fields(&obj_c, &s, &hid);
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "dispose", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.dispose(&hid);
                st.contexts.remove(&hid);
                st.canvases.remove(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });
}

fn install_handle_rpc(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedDeckState>>,
    handle_id: &str,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "execute", move |cmd, params| {
        let st = s.borrow();
        let (Some(canvas), Some(ctx)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx);
        let p = json!({
            "command": cmd.as_string().unwrap_or_default(),
            "params": json_from_js(&params),
        });
        s.borrow_mut().bump_revision("execute");
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(dispatch_rpc_js(host, "execute".to_string(), p, JsValue::NULL).await)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "rpc", move |method_val, params| {
        let method = method_val.as_string().unwrap_or_default();
        let p = json_from_js(&params);
        if method == "selection.hitTest" {
            let slice = s
                .borrow()
                .registry
                .get(&hid)
                .map_or(PanelSlice::Full, |r| r.panel_slice);
            let query = crate::host_bridge::parse_hit_test_box(&p);
            let res = hit_test_shared(&s, &query, slice);
            let val = js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        if method == "beforeStop.readbackReceipt" {
            let verb = p.get("verb").and_then(Value::as_str).unwrap_or("batch");
            let receipt = readback_receipt_shared(&s, verb);
            let val = js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        let st = s.borrow();
        let (Some(canvas), Some(ctx)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx);
        if method == "io.import" || method == "open" || method == "io.export" {
            s.borrow_mut().bump_revision(&method);
        }
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(dispatch_rpc_js(host, method, p, params).await)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn1(obj, "hitTest", move |params| {
        let p = json_from_js(&params);
        let slice = s
            .borrow()
            .registry
            .get(&hid)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        let query = crate::host_bridge::parse_hit_test_box(&p);
        let res = hit_test_shared(&s, &query, slice);
        js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null))
    });

    let s = Rc::clone(shared);
    set_handle_fn1(obj, "readbackReceipt", move |verb_val| {
        let verb = verb_val.as_string().unwrap_or_else(|| "batch".to_string());
        let receipt = readback_receipt_shared(&s, &verb);
        js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null))
    });
}

async fn mount_canvas_impl(canvas: HtmlCanvasElement, opts: JsValue) -> Result<JsValue, JsValue> {
    let mut mount_opts = MountOptions::from_json(&json_from_js(&opts));
    mount_opts.engine_id = ENGINE_ID.to_string();
    mount_opts.panel_slice = normalize_deck_slice(mount_opts.panel_slice);
    let chrome = if mount_opts.embedded_chrome {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    };
    let webgl_only = query_has("webgl");
    let shared = get_or_create_shared(mount_opts.dark);

    while shared.borrow().initializing {
        sleep(4).await;
    }
    let needs_init = shared.borrow().app.is_none();
    if needs_init {
        shared.borrow_mut().initializing = true;
    }

    let rec = shared.borrow_mut().registry.mount(&mount_opts);
    let start_res = start_runner_on_canvas(&shared, &rec.handle_id, &canvas, chrome, webgl_only).await;
    if needs_init {
        shared.borrow_mut().initializing = false;
    }
    if let Err(err) = start_res {
        shared.borrow_mut().registry.dispose(&rec.handle_id);
        emit_failed(&canvas, &err);
        return Err(js_sys::Error::new(&err).into());
    }
    emit_ready(&canvas);
    Ok(build_js_mount_handle(shared, rec.handle_id, chrome, webgl_only))
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    wasm_bindgen_futures::future_to_promise(async move { mount_canvas_impl(canvas, opts).await })
}

pub fn boot_auto_mount(document: web_sys::Document, canvas: HtmlCanvasElement) {
    wasm_bindgen_futures::spawn_local(async move {
        let dark = theme::initial_dark_mode();
        theme::sync_document_theme(dark);
        let opts = js_from_json(&json!({
            "engineId": ENGINE_ID,
            "panelSlice": "full",
            "embeddedChrome": false,
            "dark": dark,
        }));
        let res = mount_canvas_impl(canvas.clone(), opts).await;
        if let Some(el) = document.get_element_by_id(LOADING_ID) {
            match &res {
                Ok(_) => el.remove(),
                Err(e) => el.set_inner_html(&format!("Failed to start: {e:?}")),
            }
        }
    });
}
