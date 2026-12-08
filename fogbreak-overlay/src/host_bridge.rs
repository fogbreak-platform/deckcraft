//! Direct `<canvas data-host="page">` host bridge and `window.fogbreakDeckHost` RPC handle.
#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use deckcraft_engine::cmd::file::{render_png, save_bytes};
use deckcraft_engine::{Session, command_specs, find_command};
use deckcraft_ui_egui::{ControlRequest, ControlResponse, SlideApp, UI_COMMANDS};
use fogbreak_craft_mount::{HitTestBox, HitTestResult, PanelSlice, ReadbackVerifiedReceipt};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::{CustomEvent, CustomEventInit, HtmlCanvasElement};

use crate::theme;

pub const ENGINE_ID: &str = "fogbreak-deck";
pub const DEFAULT_HOST_KEY: &str = "fogbreakDeckHost";
pub const MAX_OPEN_BYTES: u64 = 512 << 20;
const POLL_MS: i32 = 16;

const PRESENTATION_EXTS: &[&str] = &["deckcraft", "pptx", "potx", "ppsx", "ppt", "pot", "pps", "txt", "md"];

#[derive(Clone)]
pub struct ExportResult {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

pub type ExportSlot = Arc<Mutex<Option<Result<ExportResult, String>>>>;
pub type ImportSlot = Arc<Mutex<Option<Result<Value, String>>>>;

pub enum HostAction {
    SetTheme(bool),
    OpenBytes {
        name: String,
        bytes: Vec<u8>,
    },
    Import {
        name: String,
        bytes: Vec<u8>,
        slot: ImportSlot,
    },
    Export {
        format: String,
        slot: ExportSlot,
        deliver_save: bool,
    },
}

#[derive(Clone, Default)]
pub struct ActionQueue(Rc<RefCell<VecDeque<HostAction>>>);

impl ActionQueue {
    pub fn push(&self, action: HostAction) {
        self.0.borrow_mut().push_back(action);
    }

    pub fn drain(&self) -> Vec<HostAction> {
        self.0.borrow_mut().drain(..).collect()
    }
}

pub type HitTestHook = Rc<dyn Fn(HitTestBox) -> HitTestResult>;
pub type ReadbackHook = Rc<dyn Fn(&str) -> ReadbackVerifiedReceipt>;

#[derive(Clone)]
pub struct HostContext {
    pub canvas: HtmlCanvasElement,
    pub ctx: egui::Context,
    pub requests: std::sync::mpsc::Sender<ControlRequest>,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
    pub on_hit_test: Option<HitTestHook>,
    pub on_readback: Option<ReadbackHook>,
}

pub fn find_auto_mount_canvas() -> Option<HtmlCanvasElement> {
    let doc = web_sys::window()?.document()?;
    let sel = format!("canvas[data-auto-mount=\"true\"][data-engine=\"{ENGINE_ID}\"]");
    if let Ok(Some(el)) = doc.query_selector(&sel)
        && let Ok(c) = el.dyn_into::<HtmlCanvasElement>()
    {
        return Some(c);
    }
    None
}

fn event_prefix(canvas: &HtmlCanvasElement) -> String {
    canvas
        .get_attribute("data-engine")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ENGINE_ID.to_string())
}

fn rpc_key(canvas: &HtmlCanvasElement) -> String {
    canvas
        .get_attribute("data-rpc-key")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOST_KEY.to_string())
}

pub fn js_from_json(value: &Value) -> JsValue {
    js_sys::JSON::parse(&value.to_string()).unwrap_or(JsValue::NULL)
}

pub fn json_from_js(value: &JsValue) -> Value {
    if value.is_undefined() || value.is_null() {
        return Value::Null;
    }
    js_sys::JSON::stringify(value)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

fn dispatch_event(canvas: &HtmlCanvasElement, suffix: &str, detail: &JsValue) {
    let name = format!("{}:{suffix}", event_prefix(canvas));
    let init = CustomEventInit::new();
    init.set_detail(detail);
    if let Ok(ev) = CustomEvent::new_with_event_init_dict(&name, &init) {
        let _ = canvas.dispatch_event(&ev);
    }
}

pub fn emit_ready(canvas: &HtmlCanvasElement) {
    let detail = js_from_json(&json!({
        "engine": ENGINE_ID,
        "version": env!("CARGO_PKG_VERSION"),
        "wgpuSetup": "existing",
        "requiresCoopCoep": false,
        "capabilities": {
            "execute": true,
            "commands": true,
            "listCommands": true,
            "describeCommand": true,
            "docInspect": true,
            "uiInspect": true,
            "screenshot": true,
            "open": true,
            "theme": true,
            "io": true,
            "mountCanvas": true,
            "hitTest": true,
            "readbackReceipt": true,
        }
    }));
    dispatch_event(canvas, "ready", &detail);
}

pub fn emit_failed(canvas: &HtmlCanvasElement, error: &str) {
    dispatch_event(canvas, "failed", &js_from_json(&json!({ "error": error })));
}

pub fn emit_dirty(canvas: &HtmlCanvasElement, dirty: bool, last: &mut Option<bool>) {
    if *last == Some(dirty) {
        return;
    }
    *last = Some(dirty);
    dispatch_event(canvas, "dirty", &js_from_json(&json!({ "dirty": dirty })));
}

pub fn deliver_save(canvas: &HtmlCanvasElement, name: &str, save_as: bool, bytes: &[u8]) {
    let detail = js_sys::Object::new();
    let arr = js_sys::Uint8Array::from(bytes);
    let _ = js_sys::Reflect::set(&detail, &"name".into(), &name.into());
    let _ = js_sys::Reflect::set(&detail, &"saveAs".into(), &save_as.into());
    let _ = js_sys::Reflect::set(&detail, &"data".into(), &arr);
    let _ = js_sys::Reflect::set(&detail, &"bytes".into(), &arr);
    dispatch_event(canvas, "save", &detail.into());
}

pub fn emit_handoff(canvas: &HtmlCanvasElement, target: &str, payload: Value) {
    dispatch_event(canvas, "handoff", &js_from_json(&json!({ "target": target, "payload": payload })));
}

pub fn emit_theme(canvas: &HtmlCanvasElement, dark: bool) {
    let mode = if dark { "dark" } else { "light" };
    dispatch_event(canvas, "theme", &js_from_json(&json!({ "theme": mode, "dark": dark })));
}

fn spec_to_json(spec: &deckcraft_engine::CommandSpec) -> Value {
    json!({
        "id": spec.id,
        "label": spec.label,
        "menu": spec.menu,
        "shortcut": spec.shortcut,
        "params": spec.params,
        "journal": spec.journal,
        "undoable": spec.undoable,
    })
}

pub fn all_command_descriptors() -> Vec<Value> {
    let mut out: Vec<Value> = command_specs().iter().map(spec_to_json).collect();
    for (id, label, shortcut, params) in UI_COMMANDS {
        out.push(json!({
            "id": id,
            "label": label,
            "shortcut": shortcut,
            "params": params,
            "ui": true,
        }));
    }
    out
}

pub fn describe_command(id: &str) -> Option<Value> {
    if let Some(spec) = find_command(id) {
        return Some(spec_to_json(spec));
    }
    UI_COMMANDS
        .iter()
        .find(|c| c.0 == id)
        .map(|(cid, label, shortcut, params)| json!({ "id": cid, "label": label, "shortcut": shortcut, "params": params, "ui": true }))
}

pub fn io_formats_json() -> Value {
    json!({
        "open": ["deckcraft", "pptx", "potx", "ppsx", "ppt", "pot", "pps", "txt", "md", "png", "jpg", "jpeg", "gif", "webp", "svg"],
        "import": ["deckcraft", "pptx", "potx", "ppsx", "ppt", "pot", "pps", "txt", "md", "png", "jpg", "jpeg", "gif", "webp", "svg"],
        "export": ["deckcraft", "pptx", "potx", "ppsx", "pdf", "png", "gif", "rtf", "outline"]
    })
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.chunks_exact(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                };
            }
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if pad < 2 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if pad < 1 {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Some(out)
}

fn parse_bytes_arg(val: &JsValue) -> Option<Vec<u8>> {
    if let Some(u8a) = val.dyn_ref::<js_sys::Uint8Array>() {
        return Some(u8a.to_vec());
    }
    if let Some(ab) = val.dyn_ref::<js_sys::ArrayBuffer>() {
        return Some(js_sys::Uint8Array::new(ab).to_vec());
    }
    if let Some(b64) = val.as_string() {
        let raw = b64.split_once("base64,").map_or(b64.as_str(), |(_, rhs)| rhs);
        return base64_decode(raw.trim());
    }
    if js_sys::Array::is_array(val) {
        let arr = js_sys::Array::from(val);
        let mut out = Vec::with_capacity(arr.length() as usize);
        for v in arr.iter() {
            let n = v.as_f64()?;
            out.push(n.clamp(0.0, 255.0) as u8);
        }
        return Some(out);
    }
    None
}

fn sanitize_name(name: &str) -> String {
    let leaf = name.trim().rsplit(['/', '\\']).next().unwrap_or("").trim();
    if leaf.is_empty() {
        "presentation.deckcraft".to_string()
    } else {
        leaf.to_string()
    }
}

fn decode_import_payload(raw_first: &JsValue, raw_second: &JsValue) -> Result<(String, Vec<u8>), String> {
    if !raw_second.is_undefined() && !raw_second.is_null() {
        let name = sanitize_name(&raw_first.as_string().unwrap_or_default());
        let bytes = parse_bytes_arg(raw_second)
            .ok_or_else(|| "expected Uint8Array, ArrayBuffer, byte array, or base64".to_string())?;
        return Ok((name, bytes));
    }
    if let Some(bytes) = parse_bytes_arg(raw_first) {
        return Ok(("presentation.deckcraft".to_string(), bytes));
    }
    let name = sanitize_name(
        &js_sys::Reflect::get(raw_first, &"name".into())
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default(),
    );
    let data = js_sys::Reflect::get(raw_first, &"bytes".into())
        .ok()
        .filter(|v| !v.is_undefined() && !v.is_null())
        .or_else(|| js_sys::Reflect::get(raw_first, &"data".into()).ok().filter(|v| !v.is_undefined() && !v.is_null()))
        .or_else(|| js_sys::Reflect::get(raw_first, &"base64".into()).ok().filter(|v| !v.is_undefined() && !v.is_null()))
        .ok_or_else(|| "missing `bytes`, `data`, or `base64` payload".to_string())?;
    let bytes = parse_bytes_arg(&data)
        .ok_or_else(|| "expected Uint8Array, ArrayBuffer, byte array, or base64".to_string())?;
    Ok((name, bytes))
}

fn open_from_js_detail(detail: &JsValue, actions: &ActionQueue, ctx: &egui::Context) -> Result<String, String> {
    let (name, bytes) = decode_import_payload(detail, &JsValue::UNDEFINED)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
        return Err(format!("file exceeds {} MiB host open limit", MAX_OPEN_BYTES >> 20));
    }
    actions.push(HostAction::OpenBytes {
        name: name.clone(),
        bytes,
    });
    ctx.request_repaint();
    Ok(name)
}

pub fn listen_open_and_theme(host: &HostContext) {
    let prefix = event_prefix(&host.canvas);
    let open_event = format!("{prefix}:open");
    let theme_event = format!("{prefix}:set-theme");

    let actions_open = host.actions.clone();
    let ctx_open = host.ctx.clone();
    let open_cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        if let Ok(cev) = ev.dyn_into::<CustomEvent>()
            && let Err(err) = open_from_js_detail(&cev.detail(), &actions_open, &ctx_open)
        {
            log::warn!("host open refused: {err}");
        }
    });
    let _ = host.canvas.add_event_listener_with_callback(&open_event, open_cb.as_ref().unchecked_ref());
    if let Some(win) = web_sys::window() {
        let _ = win.add_event_listener_with_callback(&open_event, open_cb.as_ref().unchecked_ref());
    }
    open_cb.forget();

    let actions = host.actions.clone();
    let ctx_theme = host.ctx.clone();
    let theme_cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        if let Ok(cev) = ev.dyn_into::<CustomEvent>() {
            let v = json_from_js(&cev.detail());
            if let Some(dark) = parse_dark_param(&v) {
                actions.push(HostAction::SetTheme(dark));
                ctx_theme.request_repaint();
            }
        }
    });
    let _ = host.canvas.add_event_listener_with_callback(&theme_event, theme_cb.as_ref().unchecked_ref());
    theme_cb.forget();
}

fn parse_dark_param(v: &Value) -> Option<bool> {
    if let Some(b) = v.get("dark").and_then(Value::as_bool) {
        return Some(b);
    }
    match v.get("theme").and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
        Some("dark") => Some(true),
        Some("light") => Some(false),
        _ => None,
    }
}

pub async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

struct PendingGuard {
    rx: std::sync::mpsc::Receiver<ControlResponse>,
    state: Arc<std::sync::atomic::AtomicU8>,
    done: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.done {
            ControlRequest::abandon(&self.state);
        }
    }
}

async fn send_control(host: &HostContext, method: &str, params: Value) -> Value {
    let (req, rx) = ControlRequest::new(method, params);
    let state = req.state.clone();
    if host.requests.send(req).is_err() {
        return json!({ "ok": false, "error": "app control channel disconnected" });
    }
    host.ctx.request_repaint();
    let mut guard = PendingGuard { rx, state, done: false };
    for _ in 0..600 {
        match guard.rx.try_recv() {
            Ok(reply) => {
                guard.done = true;
                return reply;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => sleep(POLL_MS).await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                guard.done = true;
                return json!({ "ok": false, "error": "app control channel disconnected" });
            }
        }
    }
    json!({ "ok": false, "error": "control request timed out" })
}

pub fn parse_hit_test_box(params: &Value) -> HitTestBox {
    let f = |key: &str| params.get(key).and_then(Value::as_f64).map_or(0.0, |v| v as f32);
    let slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse);
    let viewport_id = params
        .get("viewportId")
        .or_else(|| params.get("viewport_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    HitTestBox {
        x: f("x").clamp(0.0, 1.0),
        y: f("y").clamp(0.0, 1.0),
        width: f("width").clamp(0.0, 1.0),
        height: f("height").clamp(0.0, 1.0),
        viewport_id,
        panel_slice: slice,
    }
}

fn hit_test_value(host: &HostContext, params: &Value) -> Value {
    let query = parse_hit_test_box(params);
    let res = if let Some(cb) = &host.on_hit_test {
        cb(query)
    } else {
        HitTestResult {
            engine_id: ENGINE_ID.to_string(),
            panel_slice: query.panel_slice.unwrap_or(PanelSlice::Full),
            bbox_norm: [query.x, query.y, query.width, query.height],
            hits: Vec::new(),
        }
    };
    serde_json::to_value(res).unwrap_or(Value::Null)
}

fn readback_value(host: &HostContext, params: &Value) -> Value {
    let verb = params
        .get("verb")
        .and_then(Value::as_str)
        .unwrap_or("batch");
    let receipt = if let Some(cb) = &host.on_readback {
        cb(verb)
    } else {
        ReadbackVerifiedReceipt {
            verb: verb.to_string(),
            engine_id: ENGINE_ID.to_string(),
            verified: true,
            failing_invariants: Vec::new(),
            revision: 0,
            checksum_sha256: None,
        }
    };
    serde_json::to_value(receipt).unwrap_or(Value::Null)
}

async fn run_import_async(host: &HostContext, name: String, bytes: Vec<u8>) -> Value {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
        return json!({ "ok": false, "error": "file exceeds size limit" });
    }
    let slot: ImportSlot = Arc::new(Mutex::new(None));
    host.actions.push(HostAction::Import {
        name,
        bytes,
        slot: slot.clone(),
    });
    host.ctx.request_repaint();
    for _ in 0..600 {
        if let Some(res) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return match res {
                Ok(val) => json!({ "ok": true, "result": val }),
                Err(err) => json!({ "ok": false, "error": err }),
            };
        }
        sleep(POLL_MS).await;
    }
    json!({ "ok": false, "error": "import timed out" })
}

async fn run_export_async(host: &HostContext, format: String, deliver_save_flag: bool) -> JsValue {
    let slot: ExportSlot = Arc::new(Mutex::new(None));
    host.actions.push(HostAction::Export {
        format,
        slot: slot.clone(),
        deliver_save: deliver_save_flag,
    });
    host.ctx.request_repaint();
    for _ in 0..600 {
        if let Some(res) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return match res {
                Ok(exp) => {
                    let out = js_sys::Object::new();
                    let arr = js_sys::Uint8Array::from(exp.bytes.as_slice());
                    let _ = js_sys::Reflect::set(&out, &"ok".into(), &true.into());
                    let _ = js_sys::Reflect::set(&out, &"name".into(), &exp.name.into());
                    let _ = js_sys::Reflect::set(&out, &"mime".into(), &exp.mime.into());
                    let _ = js_sys::Reflect::set(&out, &"size".into(), &(exp.bytes.len() as f64).into());
                    let _ = js_sys::Reflect::set(&out, &"bytes".into(), &arr);
                    let _ = js_sys::Reflect::set(&out, &"data".into(), &arr);
                    out.into()
                }
                Err(err) => js_from_json(&json!({ "ok": false, "error": err })),
            };
        }
        sleep(POLL_MS).await;
    }
    js_from_json(&json!({ "ok": false, "error": "export timed out" }))
}

pub async fn dispatch_rpc_js(host: HostContext, method: String, params: Value, raw_params: JsValue) -> JsValue {
    match method.as_str() {
        "io.formats" => js_from_json(&io_formats_json()),
        "io.import" | "open" => match decode_import_payload(&raw_params, &JsValue::UNDEFINED) {
            Ok((name, bytes)) => js_from_json(&run_import_async(&host, name, bytes).await),
            Err(err) => js_from_json(&json!({ "ok": false, "error": err })),
        },
        "io.export" => {
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("deckcraft")
                .to_ascii_lowercase();
            let deliver_save_flag = params.get("deliverSave").and_then(Value::as_bool).unwrap_or(false);
            run_export_async(&host, format, deliver_save_flag).await
        }
        "selection.hitTest" => js_from_json(&hit_test_value(&host, &params)),
        "beforeStop.readbackReceipt" => js_from_json(&readback_value(&host, &params)),
        "listCommands" | "commands" => js_from_json(&Value::Array(all_command_descriptors())),
        "describeCommand" => {
            let id = params.get("id").or_else(|| params.get("command")).and_then(Value::as_str).unwrap_or("");
            describe_command(id).map_or(JsValue::NULL, |v| js_from_json(&v))
        }
        "execute" | "executeCommand" => {
            let cmd = params.get("command").or_else(|| params.get("id")).and_then(Value::as_str).unwrap_or("");
            let cmd_params = params.get("params").cloned().unwrap_or(Value::Null);
            let res = send_control(&host, "engine.execute", json!({ "command": cmd, "params": cmd_params })).await;
            js_from_json(&res)
        }
        _ => js_from_json(&run_request(host, method, params).await),
    }
}

async fn run_request(host: HostContext, method: String, params: Value) -> Value {
    match method.as_str() {
        "theme.get" => {
            let dark = *host.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            json!({ "ok": true, "result": { "theme": if dark { "dark" } else { "light" }, "dark": dark } })
        }
        "theme.set" => {
            let Some(dark) = parse_dark_param(&params) else {
                return json!({ "ok": false, "error": "expected { theme: 'light'|'dark' } or { dark: bool }" });
            };
            host.actions.push(HostAction::SetTheme(dark));
            host.ctx.request_repaint();
            json!({ "ok": true, "result": { "theme": if dark { "dark" } else { "light" }, "dark": dark } })
        }
        "ui.commands" | "engine.commands" | "command.list" => {
            json!({ "ok": true, "result": { "commands": all_command_descriptors() } })
        }
        "command.describe" => {
            let id = params.get("id").or_else(|| params.get("command")).and_then(Value::as_str).unwrap_or("");
            match describe_command(id) {
                Some(spec) => json!({ "ok": true, "result": spec }),
                None => json!({ "ok": false, "error": format!("unknown command {id:?}") }),
            }
        }
        "ui.state" => send_control(&host, "document.inspect", params).await,
        _ => send_control(&host, &method, params).await,
    }
}

fn install_async_fn(
    target: &js_sys::Object,
    name: &str,
    handler: impl Fn(JsValue, JsValue) -> js_sys::Promise + 'static,
) {
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(handler);
    let _ = js_sys::Reflect::set(target, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn install_sync_fn(
    target: &js_sys::Object,
    name: &str,
    handler: impl Fn(JsValue, JsValue) -> JsValue + 'static,
) {
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> JsValue>::new(handler);
    let _ = js_sys::Reflect::set(target, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn install_core_methods(obj: &js_sys::Object, host: &HostContext) {
    let h = host.clone();
    install_async_fn(obj, "request", move |m, p| {
        let h = h.clone();
        let method = m.as_string().unwrap_or_default();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(dispatch_rpc_js(h, method, params, p).await) })
    });

    for alias in ["execute", "executeCommand"] {
        let h = host.clone();
        install_async_fn(obj, alias, move |c, p| {
            let h = h.clone();
            let cmd = c.as_string().unwrap_or_default();
            let params = json_from_js(&p);
            wasm_bindgen_futures::future_to_promise(async move {
                let res = send_control(&h, "engine.execute", json!({ "command": cmd, "params": params })).await;
                Ok(js_from_json(&res))
            })
        });
    }

    install_sync_fn(obj, "commands", |_, _| js_from_json(&Value::Array(all_command_descriptors())));

    install_sync_fn(obj, "listCommands", |q, _| {
        let filter = q.as_string().map(|s| s.to_ascii_lowercase());
        let list: Vec<Value> = all_command_descriptors()
            .into_iter()
            .filter(|v| {
                let Some(f) = &filter else { return true };
                let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                let label = v.get("label").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                id.contains(f) || label.contains(f)
            })
            .collect();
        js_from_json(&Value::Array(list))
    });

    install_sync_fn(obj, "describeCommand", |id, _| {
        let key = id.as_string().unwrap_or_default();
        describe_command(&key).map_or(JsValue::NULL, |v| js_from_json(&v))
    });
}

fn install_inspect_methods(obj: &js_sys::Object, host: &HostContext) {
    for alias in ["docInspect", "inspect"] {
        let h = host.clone();
        install_async_fn(obj, alias, move |p, _| {
            let h = h.clone();
            let params = json_from_js(&p);
            wasm_bindgen_futures::future_to_promise(async move {
                Ok(js_from_json(&send_control(&h, "document.inspect", params).await))
            })
        });
    }

    let h = host.clone();
    install_async_fn(obj, "uiInspect", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(js_from_json(&send_control(&h, "ui.inspect", params).await))
        })
    });

    let h = host.clone();
    install_async_fn(obj, "screenshot", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(js_from_json(&send_control(&h, "ui.screenshot", params).await))
        })
    });

    let h = host.clone();
    install_sync_fn(obj, "open", move |name_val, bytes_val| {
        let (name, bytes) = match decode_import_payload(&name_val, &bytes_val) {
            Ok(pair) => pair,
            Err(err) => return js_from_json(&json!({ "ok": false, "error": err })),
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
            return js_from_json(&json!({ "ok": false, "error": "file exceeds size limit" }));
        }
        h.actions.push(HostAction::OpenBytes {
            name: name.clone(),
            bytes,
        });
        h.ctx.request_repaint();
        js_from_json(&json!({ "ok": true, "name": name }))
    });

    let c = host.canvas.clone();
    install_sync_fn(obj, "emitHandoff", move |target, payload| {
        let t = target.as_string().unwrap_or_default();
        emit_handoff(&c, &t, json_from_js(&payload));
        JsValue::TRUE
    });

    let h = host.clone();
    install_sync_fn(obj, "setTheme", move |mode, _| {
        let dark = mode
            .as_bool()
            .or_else(|| mode.as_string().map(|s| s.eq_ignore_ascii_case("dark")))
            .unwrap_or(false);
        h.actions.push(HostAction::SetTheme(dark));
        h.ctx.request_repaint();
        js_from_json(&json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
    });

    let h = host.clone();
    install_sync_fn(obj, "hitTest", move |arg, _| {
        let p = json_from_js(&arg);
        js_from_json(&hit_test_value(&h, &p))
    });

    let h = host.clone();
    install_sync_fn(obj, "readbackReceipt", move |arg, _| {
        let p = if let Some(s) = arg.as_string() {
            json!({ "verb": s })
        } else {
            json_from_js(&arg)
        };
        js_from_json(&readback_value(&h, &p))
    });
}

fn build_io_object(host: &HostContext) -> js_sys::Object {
    let io_obj = js_sys::Object::new();
    install_sync_fn(&io_obj, "formats", |_, _| js_from_json(&io_formats_json()));

    let h = host.clone();
    install_async_fn(&io_obj, "import", move |name_val, bytes_val| {
        let h = h.clone();
        let decoded = decode_import_payload(&name_val, &bytes_val);
        wasm_bindgen_futures::future_to_promise(async move {
            let (name, bytes) = match decoded {
                Ok(pair) => pair,
                Err(err) => return Ok(js_from_json(&json!({ "ok": false, "error": err }))),
            };
            Ok(js_from_json(&run_import_async(&h, name, bytes).await))
        })
    });

    let h = host.clone();
    install_async_fn(&io_obj, "export", move |opts_val, _| {
        let h = h.clone();
        let opts = json_from_js(&opts_val);
        let format = opts.get("format").and_then(Value::as_str).unwrap_or("deckcraft").to_ascii_lowercase();
        let deliver_save_flag = opts.get("deliverSave").and_then(Value::as_bool).unwrap_or(false);
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(run_export_async(&h, format, deliver_save_flag).await)
        })
    });
    io_obj
}

pub fn install_host_rpc(host: &HostContext) {
    let Some(win) = web_sys::window() else { return };
    let key = rpc_key(&host.canvas);
    let obj = js_sys::Object::new();
    install_core_methods(&obj, host);
    install_inspect_methods(&obj, host);
    let io_obj = build_io_object(host);
    let _ = js_sys::Reflect::set(&obj, &"io".into(), &io_obj);
    let _ = js_sys::Reflect::set(&obj, &"engine".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&win, &key.into(), &obj);
}

fn export_active_deck(session: &Session, format: &str) -> Result<ExportResult, String> {
    let st = session.active().ok_or_else(|| "no active presentation".to_string())?;
    let base = sanitize_name(&st.title());
    let stem = base
        .strip_suffix(".deckcraft")
        .or_else(|| base.strip_suffix(".pptx"))
        .unwrap_or(&base);
    match format {
        "png" => {
            let (bytes, _, _) = render_png(&st.doc, st.selection.slide, 1.0, false);
            Ok(ExportResult { name: format!("{stem}.png"), mime: "image/png".into(), bytes })
        }
        "pptx" => {
            let bytes = save_bytes(&st.doc, "pptx").map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.pptx"),
                mime: "application/vnd.openxmlformats-officedocument.presentationml.presentation".into(),
                bytes,
            })
        }
        "potx" => {
            let bytes = save_bytes(&st.doc, "potx").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.potx"), mime: "application/octet-stream".into(), bytes })
        }
        "ppsx" => {
            let bytes = save_bytes(&st.doc, "ppsx").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.ppsx"), mime: "application/octet-stream".into(), bytes })
        }
        "pdf" => {
            let bytes = save_bytes(&st.doc, "pdf").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.pdf"), mime: "application/pdf".into(), bytes })
        }
        "gif" => {
            let bytes = save_bytes(&st.doc, "gif").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.gif"), mime: "image/gif".into(), bytes })
        }
        "rtf" => {
            let bytes = save_bytes(&st.doc, "rtf").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.rtf"), mime: "application/rtf".into(), bytes })
        }
        "outline" | "txt" => {
            let bytes = save_bytes(&st.doc, "outline").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.txt"), mime: "text/plain".into(), bytes })
        }
        _ => {
            let bytes = save_bytes(&st.doc, "deckcraft").map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{stem}.deckcraft"), mime: "application/zip".into(), bytes })
        }
    }
}

fn is_presentation_ext(name: &str) -> bool {
    name.rsplit('.').next().is_some_and(|ext| PRESENTATION_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

pub fn process_actions(
    app: &mut SlideApp,
    ctx: &egui::Context,
    canvas: &HtmlCanvasElement,
    actions: &ActionQueue,
    dark_state: &Arc<Mutex<bool>>,
) {
    for action in actions.drain() {
        match action {
            HostAction::SetTheme(dark) => {
                *dark_state.lock().unwrap_or_else(|e| e.into_inner()) = dark;
                let _ = app.run("view.dark", json!({ "on": dark }));
                theme::sync_document_theme(dark);
                theme::apply_palette(ctx, dark);
                emit_theme(canvas, dark);
            }
            HostAction::OpenBytes { name, bytes } => {
                if is_presentation_ext(&name) {
                    app.open_from_host(Some(&name), &bytes);
                } else {
                    app.open_or_insert_bytes(&name, &bytes);
                }
            }
            HostAction::Import { name, bytes, slot } => {
                if is_presentation_ext(&name) {
                    app.open_from_host(Some(&name), &bytes);
                } else {
                    app.open_or_insert_bytes(&name, &bytes);
                }
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ok(json!({ "name": name })));
            }
            HostAction::Export { format, slot, deliver_save: do_save } => {
                let res = export_active_deck(&app.session, &format);
                if do_save
                    && let Ok(exp) = &res
                {
                    deliver_save(canvas, &exp.name, false, &exp.bytes);
                }
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            }
        }
    }
}
