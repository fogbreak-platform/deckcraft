//! Fogbreak Deck in the browser (wasm32): `<canvas data-host="page">` host over full `SlideApp`.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

#[cfg(target_arch = "wasm32")]
pub mod host_bridge;
pub mod theme;

#[cfg(target_arch = "wasm32")]
mod web {
    use std::sync::{Arc, Mutex};

    use deckcraft_engine::Session;
    use deckcraft_ui_egui::{ControlRequest, Inbox, InboxEvent, InboxFile, Services, SlideApp};
    use serde_json::json;
    use wasm_bindgen::JsCast as _;

    use crate::{host_bridge, theme};

    const PRESENTATION_EXTS: &[&str] = &["deckcraft", "pptx", "potx", "ppsx", "ppt", "pot", "pps", "txt", "md"];
    const PICTURE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];
    const AUDIO_EXTS: &[&str] = &["wav", "mp3", "m4a", "aac", "flac", "ogg", "opus", "aif", "aiff"];
    const VIDEO_EXTS: &[&str] = &["mp4", "m4v", "mov", "webm"];

    struct WebShell {
        app: SlideApp,
        inbox: Inbox,
        canvas: web_sys::HtmlCanvasElement,
        actions: host_bridge::ActionQueue,
        dark_state: Arc<Mutex<bool>>,
        last_dirty: Option<bool>,
    }

    impl eframe::App for WebShell {
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            host_bridge::process_actions(&mut self.app, ctx, &self.canvas, &self.actions, &self.dark_state);
            self.app.logic(ctx);
            self.app.close_path(ctx);
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ctx, dark);
            let dirty = self.app.session.documents().iter().any(|d| d.is_dirty());
            host_bridge::emit_dirty(&self.canvas, dirty, &mut self.last_dirty);
        }

        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            for f in std::mem::take(&mut raw.dropped_files) {
                let id = self.app.begin_external_file("drop");
                let inbox = self.inbox.clone();
                let ctx = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let name = f.path().file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "dropped".into());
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
            self.app.raw_input_hook(ctx, raw);
            self.app.before_input(ctx);
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            self.app.ui(ui);
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ui.ctx(), dark);
        }
    }

    fn push_inbox(inbox: &Inbox, event: InboxEvent) {
        inbox.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }

    fn services(inbox: Inbox, ctx: egui::Context, canvas: web_sys::HtmlCanvasElement) -> Services {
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
                host_bridge::deliver_save(&canvas_w, name, false, bytes);
                Ok(())
            })),
            download: Some(Box::new(move |name: &str, bytes: &[u8]| {
                host_bridge::deliver_save(&canvas_d, name, false, bytes);
            })),
            inbox: Some(inbox),
            ..Default::default()
        }
    }

    fn query_has(key: &str) -> bool {
        web_sys::window()
            .and_then(|w| w.location().search().ok())
            .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
            .is_some_and(|p| p.has(key))
    }

    fn build_shell(cc: &eframe::CreationContext<'_>, canvas: web_sys::HtmlCanvasElement, dark: bool) -> WebShell {
        deckcraft_ui_egui::install_ime_pass_hooks(&cc.egui_ctx);
        deckcraft_ui_egui::framework::install_headless(&cc.egui_ctx);

        let inbox = Inbox::default();
        let services = services(inbox.clone(), cc.egui_ctx.clone(), canvas.clone());
        let mut app = SlideApp::new(Session::new(), services);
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

        let (tx, rx): (std::sync::mpsc::Sender<ControlRequest>, std::sync::mpsc::Receiver<ControlRequest>) = std::sync::mpsc::channel();
        app.control_rx = Some(rx);

        let actions = host_bridge::ActionQueue::default();
        let dark_state = Arc::new(Mutex::new(dark));
        let host_ctx = host_bridge::HostContext {
            canvas: canvas.clone(),
            ctx: cc.egui_ctx.clone(),
            requests: tx,
            actions: actions.clone(),
            dark_state: dark_state.clone(),
        };
        host_bridge::listen_open_and_theme(&host_ctx);
        host_bridge::install_host_rpc(&host_ctx);
        host_bridge::emit_ready(&canvas);

        WebShell {
            app,
            inbox,
            canvas,
            actions,
            dark_state,
            last_dirty: None,
        }
    }

    pub fn run() {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        let dark = theme::initial_dark_mode();
        theme::sync_document_theme(dark);

        wasm_bindgen_futures::spawn_local(async move {
            let Some(canvas) = host_bridge::find_page_canvas() else {
                log::error!("missing <canvas data-host=\"page\" data-engine=\"fogbreak-deck\">");
                return;
            };
            let canvas_for_err = canvas.clone();
            let mut options = eframe::WebOptions::default();
            if query_has("webgl")
                && let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup
            {
                create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
            }
            let started = eframe::WebRunner::new()
                .start(
                    canvas.clone(),
                    options,
                    Box::new(move |cc| Ok(Box::new(build_shell(cc, canvas, dark)))),
                )
                .await;
            finish_boot(&canvas_for_err, started);
        });
    }

    fn finish_boot(canvas: &web_sys::HtmlCanvasElement, started: Result<(), wasm_bindgen::JsValue>) {
        let msg = started.as_ref().err().map(|e| format!("{e:?}"));
        if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id("fogbreak_loading")) {
            match &msg {
                None => el.remove(),
                Some(err) => el.set_text_content(Some(&format!("Failed to start: {err}"))),
            }
        }
        if let Some(err) = msg {
            host_bridge::emit_failed(canvas, &err);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-deck targets wasm32; build with `trunk build --release` inside fogbreak-overlay/");
}
