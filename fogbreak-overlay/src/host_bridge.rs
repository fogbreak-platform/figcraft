//! Direct `<canvas data-host="page">` host bridge and `window.fogbreakFigHost` RPC handle.
#![cfg(target_arch = "wasm32")]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use figcraft_doc::{ExportFormat, NodeId, NodeKind};
use figcraft_engine::cmd::file::{export_bytes, file_bytes, fig_bytes, frames_pdf};
use figcraft_engine::{Session, all_commands, find_command};
use figcraft_ui_egui::{ControlReply, ControlRequest, FigApp, RequestGate, pending_open};
use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, PanelSlice, ReadbackVerifiedReceipt,
};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::{CustomEvent, CustomEventInit, HtmlCanvasElement};

use crate::theme;

pub const ENGINE_ID: &str = "fogbreak-fig";
pub const DEFAULT_HOST_KEY: &str = "fogbreakFigHost";
pub const MAX_OPEN_BYTES: u64 = 512 << 20;
const POLL_MS: i32 = 16;

#[derive(Clone)]
pub struct ExportResult {
    pub name: String,
    pub mime: String,
    pub format: String,
    pub bytes: Vec<u8>,
}

type ExportSlot = Arc<Mutex<Option<Result<ExportResult, String>>>>;

pub enum HostAction {
    SetTheme(bool),
    OpenBytes {
        name: String,
        bytes: Vec<u8>,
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

#[derive(Clone)]
pub struct HostContext {
    pub canvas: HtmlCanvasElement,
    pub ctx: egui::Context,
    pub control_pending: Rc<RefCell<Vec<ControlRequest>>>,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
    pub next_id: Rc<Cell<u64>>,
}

pub fn find_page_canvas() -> Option<HtmlCanvasElement> {
    let doc = web_sys::window()?.document()?;
    let sel = format!("canvas[data-host=\"page\"][data-engine=\"{ENGINE_ID}\"]");
    if let Ok(Some(el)) = doc.query_selector(&sel)
        && let Ok(c) = el.dyn_into::<HtmlCanvasElement>()
    {
        return Some(c);
    }
    doc.get_element_by_id("fogbreak_canvas")
        .and_then(|e| e.dyn_into::<HtmlCanvasElement>().ok())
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

pub fn emit_lifecycle(canvas: &HtmlCanvasElement, suffix: &str, detail: &Value) {
    dispatch_event(canvas, suffix, &js_from_json(detail));
}

pub fn emit_ready(canvas: &HtmlCanvasElement) {
    let detail = js_from_json(&json!({
        "engine": ENGINE_ID,
        "version": env!("CARGO_PKG_VERSION"),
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
            "multiMount": true,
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
    dispatch_event(
        canvas,
        "handoff",
        &js_from_json(&json!({ "target": target, "payload": payload })),
    );
}

pub fn emit_theme(canvas: &HtmlCanvasElement, dark: bool) {
    let mode = if dark { "dark" } else { "light" };
    dispatch_event(
        canvas,
        "theme",
        &js_from_json(&json!({ "theme": mode, "dark": dark })),
    );
}

fn spec_to_json(spec: &figcraft_engine::CommandSpec) -> Value {
    json!({
        "id": spec.id,
        "label": spec.label,
        "params": spec.params,
        "menu": spec.menu(),
        "shortcut": spec.shortcut(),
        "undoable": spec.history,
    })
}

pub fn all_command_descriptors() -> Vec<Value> {
    all_commands().iter().map(spec_to_json).collect()
}

pub fn describe_command(id: &str) -> Option<Value> {
    find_command(id).map(spec_to_json)
}

fn parse_bytes_arg(val: &JsValue) -> Option<Vec<u8>> {
    if let Some(s) = val.as_string() {
        return base64::engine::general_purpose::STANDARD
            .decode(s.trim())
            .ok();
    }
    if let Some(u8a) = val.dyn_ref::<js_sys::Uint8Array>() {
        return Some(u8a.to_vec());
    }
    if let Some(ab) = val.dyn_ref::<js_sys::ArrayBuffer>() {
        return Some(js_sys::Uint8Array::new(ab).to_vec());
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

fn parse_bytes_from_json(params: &Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = params.get("base64").and_then(Value::as_str) {
        return base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("invalid base64: {e}"));
    }
    let raw = params.get("bytes").or_else(|| params.get("data"));
    if let Some(Value::String(s)) = raw {
        return base64::engine::general_purpose::STANDARD
            .decode(s.trim())
            .map_err(|e| format!("invalid base64: {e}"));
    }
    if let Some(Value::Array(items)) = raw {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let n = item.as_u64().ok_or("byte array element must be numeric")?;
            out.push(n.min(255) as u8);
        }
        return Ok(out);
    }
    Err("missing `base64`, `bytes`, or `data` payload".to_string())
}

fn sanitize_name(name: &str) -> String {
    let leaf = name.trim().rsplit(['/', '\\']).next().unwrap_or("").trim();
    if leaf.is_empty() {
        "design.figcraft".to_string()
    } else {
        leaf.to_string()
    }
}

fn io_formats_value() -> Value {
    json!({
        "open": ["figcraft", "fig", "json", "penpot", "sketch", "svg", "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff"],
        "import": ["figcraft", "fig", "json", "penpot", "sketch", "svg", "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff"],
        "export": ["figcraft", "fig", "json", "svg", "pdf", "png", "jpg", "webp"]
    })
}

fn open_from_js_detail(
    detail: &JsValue,
    actions: &ActionQueue,
    ctx: &egui::Context,
) -> Result<String, String> {
    let raw_name = js_sys::Reflect::get(detail, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let name = sanitize_name(&raw_name);
    let data = js_sys::Reflect::get(detail, &"bytes".into())
        .ok()
        .filter(|v| !v.is_undefined() && !v.is_null())
        .or_else(|| js_sys::Reflect::get(detail, &"data".into()).ok())
        .ok_or_else(|| "missing `bytes` or `data` payload".to_string())?;
    let bytes =
        parse_bytes_arg(&data).ok_or_else(|| "expected Uint8Array, ArrayBuffer, or byte array".to_string())?;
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
    let _ = host
        .canvas
        .add_event_listener_with_callback(&open_event, open_cb.as_ref().unchecked_ref());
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
    let _ = host
        .canvas
        .add_event_listener_with_callback(&theme_event, theme_cb.as_ref().unchecked_ref());
    theme_cb.forget();
}

fn parse_dark_param(v: &Value) -> Option<bool> {
    if let Some(b) = v.get("dark").and_then(Value::as_bool) {
        return Some(b);
    }
    match v
        .get("theme")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("dark") => Some(true),
        Some("light") => Some(false),
        _ => None,
    }
}

async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

struct WaitingReply {
    rx: Receiver<ControlReply>,
    gate: RequestGate,
    done: bool,
}

impl Drop for WaitingReply {
    fn drop(&mut self) {
        if !self.done {
            self.gate.cancel_if_open();
        }
    }
}

pub async fn send_control(host: &HostContext, method: &str, params: Value) -> Value {
    let (reply, rx) = std::sync::mpsc::channel();
    let id = host.next_id.get().wrapping_add(1);
    host.next_id.set(id);
    let gate = RequestGate::new();
    host.control_pending.borrow_mut().push(ControlRequest {
        id: json!(id),
        method: method.to_string(),
        params,
        reply,
        state: gate.clone(),
    });
    host.ctx.request_repaint();
    let mut waiting = WaitingReply {
        rx,
        gate,
        done: false,
    };
    for _ in 0..600 {
        match waiting.rx.try_recv() {
            Ok(ControlReply { result, .. }) => {
                waiting.done = true;
                return match result {
                    Ok(v) => json!({ "ok": true, "result": v }),
                    Err(e) => json!({ "ok": false, "error": e }),
                };
            }
            Err(TryRecvError::Empty) => sleep(POLL_MS).await,
            Err(TryRecvError::Disconnected) => {
                waiting.done = true;
                return json!({ "ok": false, "error": "app control channel disconnected" });
            }
        }
    }
    json!({ "ok": false, "error": "control request timed out" })
}

async fn run_io_export_json(host: &HostContext, params: &Value) -> Value {
    let format = params
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("figcraft")
        .to_ascii_lowercase();
    let deliver_save_flag = params
        .get("deliverSave")
        .and_then(Value::as_bool)
        .unwrap_or(false);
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
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&exp.bytes);
                    json!({
                        "ok": true,
                        "result": {
                            "name": exp.name,
                            "format": exp.format,
                            "mimeType": exp.mime,
                            "bytes": exp.bytes.len(),
                            "base64": b64,
                        }
                    })
                }
                Err(err) => json!({ "ok": false, "error": err }),
            };
        }
        sleep(POLL_MS).await;
    }
    json!({ "ok": false, "error": "export timed out" })
}

pub async fn run_request(host: HostContext, method: String, params: Value) -> Value {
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
        "ui.commands" | "engine.commands" | "command.list" | "commands.list" => {
            json!({ "ok": true, "result": { "commands": all_command_descriptors() } })
        }
        "command.describe" | "commands.describe" => {
            let id = params
                .get("id")
                .or_else(|| params.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match describe_command(id) {
                Some(spec) => json!({ "ok": true, "result": spec }),
                None => json!({ "ok": false, "error": format!("unknown command {id:?}") }),
            }
        }
        "io.formats" => json!({ "ok": true, "result": io_formats_value() }),
        "io.import" => {
            let name = sanitize_name(
                params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("design.figcraft"),
            );
            let bytes = match parse_bytes_from_json(&params) {
                Ok(b) => b,
                Err(err) => return json!({ "ok": false, "error": err }),
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
                return json!({ "ok": false, "error": "file exceeds size limit" });
            }
            let len = bytes.len();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let res = send_control(
                &host,
                "engine.execute",
                json!({ "command": "file.open", "params": { "name": name, "data": b64 } }),
            )
            .await;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                json!({ "ok": true, "result": { "ok": true, "name": name, "bytes": len, "result": res.get("result").cloned().unwrap_or(Value::Null) } })
            } else {
                res
            }
        }
        "io.export" => run_io_export_json(&host, &params).await,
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
        wasm_bindgen_futures::future_to_promise(async move {
            Ok(js_from_json(&run_request(h, method, params).await))
        })
    });

    for alias in ["execute", "executeCommand"] {
        let h = host.clone();
        install_async_fn(obj, alias, move |c, p| {
            let h = h.clone();
            let cmd = c.as_string().unwrap_or_default();
            let params = json_from_js(&p);
            wasm_bindgen_futures::future_to_promise(async move {
                let res = send_control(
                    &h,
                    "engine.execute",
                    json!({ "command": cmd, "params": params }),
                )
                .await;
                Ok(js_from_json(&res))
            })
        });
    }

    install_sync_fn(obj, "commands", |_, _| {
        js_from_json(&Value::Array(all_command_descriptors()))
    });

    install_sync_fn(obj, "listCommands", |q, _| {
        let filter = q.as_string().map(|s| s.to_ascii_lowercase());
        let list: Vec<Value> = all_command_descriptors()
            .into_iter()
            .filter(|v| {
                let Some(f) = &filter else { return true };
                let id = v
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let label = v
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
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
                Ok(js_from_json(
                    &send_control(&h, "document.inspect", params).await,
                ))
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
            Ok(js_from_json(
                &send_control(&h, "ui.screenshot", params).await,
            ))
        })
    });

    let h = host.clone();
    install_sync_fn(obj, "open", move |name_val, bytes_val| {
        let name = sanitize_name(&name_val.as_string().unwrap_or_default());
        let Some(bytes) = parse_bytes_arg(&bytes_val) else {
            return js_from_json(&json!({ "ok": false, "error": "expected byte buffer" }));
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
}

fn build_io_object(host: &HostContext) -> js_sys::Object {
    let io_obj = js_sys::Object::new();
    install_sync_fn(&io_obj, "formats", |_, _| js_from_json(&io_formats_value()));

    let h = host.clone();
    install_async_fn(&io_obj, "import", move |name_val, bytes_val| {
        let h = h.clone();
        let name = sanitize_name(&name_val.as_string().unwrap_or_default());
        let parsed = parse_bytes_arg(&bytes_val);
        wasm_bindgen_futures::future_to_promise(async move {
            let Some(bytes) = parsed else {
                return Ok(js_from_json(
                    &json!({ "ok": false, "error": "expected Uint8Array, ArrayBuffer, or base64" }),
                ));
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
                return Ok(js_from_json(
                    &json!({ "ok": false, "error": "file exceeds size limit" }),
                ));
            }
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            let res = send_control(
                &h,
                "engine.execute",
                json!({ "command": "file.open", "params": { "name": name, "data": data } }),
            )
            .await;
            Ok(js_from_json(&res))
        })
    });

    let h = host.clone();
    install_async_fn(&io_obj, "export", move |opts_val, _| {
        let h = h.clone();
        let opts = json_from_js(&opts_val);
        let format = opts
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("figcraft")
            .to_ascii_lowercase();
        let deliver_save_flag = opts
            .get("deliverSave")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let slot: ExportSlot = Arc::new(Mutex::new(None));
        h.actions.push(HostAction::Export {
            format,
            slot: slot.clone(),
            deliver_save: deliver_save_flag,
        });
        h.ctx.request_repaint();
        wasm_bindgen_futures::future_to_promise(async move {
            for _ in 0..600 {
                if let Some(res) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    return match res {
                        Ok(exp) => {
                            let out = js_sys::Object::new();
                            let arr = js_sys::Uint8Array::from(exp.bytes.as_slice());
                            let _ = js_sys::Reflect::set(&out, &"ok".into(), &true.into());
                            let _ = js_sys::Reflect::set(&out, &"name".into(), &exp.name.into());
                            let _ = js_sys::Reflect::set(&out, &"mime".into(), &exp.mime.into());
                            let _ =
                                js_sys::Reflect::set(&out, &"format".into(), &exp.format.into());
                            let _ = js_sys::Reflect::set(&out, &"bytes".into(), &arr);
                            let _ = js_sys::Reflect::set(&out, &"data".into(), &arr);
                            Ok(out.into())
                        }
                        Err(err) => Ok(js_from_json(&json!({ "ok": false, "error": err }))),
                    };
                }
                sleep(POLL_MS).await;
            }
            Ok(js_from_json(
                &json!({ "ok": false, "error": "export timed out" }),
            ))
        })
    });
    io_obj
}

pub fn build_host_rpc_object(host: &HostContext) -> js_sys::Object {
    let obj = js_sys::Object::new();
    install_core_methods(&obj, host);
    install_inspect_methods(&obj, host);
    let io_obj = build_io_object(host);
    let _ = js_sys::Reflect::set(&obj, &"io".into(), &io_obj);
    let _ = js_sys::Reflect::set(&obj, &"engine".into(), &ENGINE_ID.into());
    obj
}

pub fn install_host_rpc(host: &HostContext) -> js_sys::Object {
    let obj = build_host_rpc_object(host);
    if let Some(win) = web_sys::window() {
        let key = rpc_key(&host.canvas);
        let _ = js_sys::Reflect::set(&win, &key.into(), &obj);
    }
    obj
}

fn export_targets(session: &Session) -> Result<Vec<NodeId>, String> {
    let ds = session.ds().map_err(|e| e.to_string())?;
    if !ds.selection.is_empty() {
        return Ok(ds.selection.clone());
    }
    let children = ds
        .doc
        .node(ds.page)
        .map(|n| n.children.clone())
        .unwrap_or_default();
    if children.is_empty() {
        return Err("no layers on active page to export".to_string());
    }
    Ok(children)
}

fn export_active_document(session: &Session, format: &str) -> Result<ExportResult, String> {
    let ds = session.ds().map_err(|e| e.to_string())?;
    let base = sanitize_name(&ds.doc.name);
    let stem = base
        .strip_suffix(".figcraft")
        .or_else(|| base.strip_suffix(".fig"))
        .unwrap_or(&base);
    match format {
        "json" => {
            let v = figcraft_format::to_json(&ds.doc).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.json"),
                mime: "application/json".into(),
                format: "json".into(),
                bytes,
            })
        }
        "fig" => {
            let (bytes, _) = fig_bytes(&ds.doc).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.fig"),
                mime: "application/octet-stream".into(),
                format: "fig".into(),
                bytes,
            })
        }
        "svg" => {
            let ids = export_targets(session)?;
            let bytes =
                export_bytes(&ds.doc, &ids, ExportFormat::Svg, 1.0).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.svg"),
                mime: "image/svg+xml".into(),
                format: "svg".into(),
                bytes,
            })
        }
        "pdf" => {
            if let Ok((bytes, _)) = frames_pdf(&ds.doc, ds.page, &Default::default()) {
                return Ok(ExportResult {
                    name: format!("{stem}.pdf"),
                    mime: "application/pdf".into(),
                    format: "pdf".into(),
                    bytes,
                });
            }
            let ids = export_targets(session)?;
            let bytes =
                export_bytes(&ds.doc, &ids, ExportFormat::Pdf, 1.0).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.pdf"),
                mime: "application/pdf".into(),
                format: "pdf".into(),
                bytes,
            })
        }
        "png" => {
            let ids = export_targets(session)?;
            let bytes =
                export_bytes(&ds.doc, &ids, ExportFormat::Png, 2.0).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.png"),
                mime: "image/png".into(),
                format: "png".into(),
                bytes,
            })
        }
        "jpg" | "jpeg" => {
            let ids = export_targets(session)?;
            let bytes =
                export_bytes(&ds.doc, &ids, ExportFormat::Jpg, 2.0).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.jpg"),
                mime: "image/jpeg".into(),
                format: "jpg".into(),
                bytes,
            })
        }
        "webp" => {
            let ids = export_targets(session)?;
            let bytes =
                export_bytes(&ds.doc, &ids, ExportFormat::Webp, 2.0).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.webp"),
                mime: "image/webp".into(),
                format: "webp".into(),
                bytes,
            })
        }
        _ => {
            let bytes = file_bytes(ds).map_err(|e| e.to_string())?;
            Ok(ExportResult {
                name: format!("{stem}.figcraft"),
                mime: "application/zip".into(),
                format: "figcraft".into(),
                bytes,
            })
        }
    }
}

pub fn process_actions(
    fig: &mut FigApp,
    ctx: &egui::Context,
    canvas: &HtmlCanvasElement,
    actions: &ActionQueue,
    dark_state: &Arc<Mutex<bool>>,
) {
    for action in actions.drain() {
        match action {
            HostAction::SetTheme(dark) => {
                *dark_state.lock().unwrap_or_else(|e| e.into_inner()) = dark;
                fig.session.prefs.theme = if dark { "dark" } else { "light" }.to_string();
                theme::sync_document_theme(dark);
                theme::apply_palette(ctx, dark);
                emit_theme(canvas, dark);
            }
            HostAction::OpenBytes { name, bytes } => {
                let read: figcraft_ui_egui::ReadFuture = Box::pin(std::future::ready(Ok(bytes)));
                fig.ui.pending_opens.push(pending_open::PendingOpen {
                    label: name.clone(),
                    params: json!({ "name": name }),
                    command: "file.open",
                    target: None,
                    read: Some(read),
                });
            }
            HostAction::Export {
                format,
                slot,
                deliver_save: do_save,
            } => {
                let res = export_active_document(&fig.session, &format);
                if do_save && let Ok(exp) = &res {
                    deliver_save(canvas, &exp.name, false, &exp.bytes);
                }
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            }
        }
    }
}

pub fn parse_hit_test_box(params: &Value, default_slice: PanelSlice) -> HitTestBox {
    let box_obj = params.get("bbox").unwrap_or(params);
    let x = box_obj
        .get("x")
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let y = box_obj
        .get("y")
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let width = box_obj
        .get("width")
        .or_else(|| box_obj.get("w"))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let height = box_obj
        .get("height")
        .or_else(|| box_obj.get("h"))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let viewport_id = params
        .get("viewportId")
        .or_else(|| params.get("viewport_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let panel_slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .or(Some(default_slice));
    HitTestBox {
        x,
        y,
        width,
        height,
        viewport_id,
        panel_slice,
    }
}

fn node_kind_label(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Page { .. } => "page",
        NodeKind::Frame => "frame",
        NodeKind::Group => "group",
        NodeKind::Section { .. } => "section",
        NodeKind::Rectangle => "rectangle",
        NodeKind::Ellipse { .. } => "ellipse",
        NodeKind::Polygon { .. } => "polygon",
        NodeKind::Star { .. } => "star",
        NodeKind::Line => "line",
        NodeKind::Vector { .. } => "vector",
        NodeKind::Text(_) => "text",
        NodeKind::BooleanOp { .. } => "boolean_op",
        NodeKind::Component { .. } => "component",
        NodeKind::ComponentSet { .. } => "component_set",
        NodeKind::Instance { .. } => "instance",
        NodeKind::Slice => "slice",
    }
}

fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2];
    let ay1 = a[1] + a[3];
    let bx1 = b[0] + b[2];
    let by1 = b[1] + b[3];
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

struct NodeHitQuery<'a> {
    doc: &'a figcraft_doc::Document,
    selection: &'a [NodeId],
    page_id: NodeId,
    page_rect: [f64; 4],
    query_bbox: [f32; 4],
}

fn collect_node_hits(
    q: &NodeHitQuery<'_>,
    node_id: NodeId,
    depth: usize,
    hits: &mut Vec<HitTarget>,
) {
    if depth > 64 || hits.len() >= 128 {
        return;
    }
    let Some(node) = q.doc.node(node_id) else {
        return;
    };
    if !node.visible {
        return;
    }
    if node_id != q.page_id
        && let Some(wb) = q.doc.world_bounds(node_id)
    {
        let pw = q.page_rect[2].max(1.0);
        let ph = q.page_rect[3].max(1.0);
        let nx = ((wb.x0 - q.page_rect[0]) / pw).clamp(0.0, 1.0) as f32;
        let ny = ((wb.y0 - q.page_rect[1]) / ph).clamp(0.0, 1.0) as f32;
        let nw = (wb.width() / pw).clamp(0.0, 1.0) as f32;
        let nh = (wb.height() / ph).clamp(0.0, 1.0) as f32;
        let norm = [nx, ny, nw, nh];
        if boxes_overlap(norm, q.query_bbox) {
            hits.push(HitTarget {
                node_id: node_id.0.to_string(),
                kind: node_kind_label(&node.kind).to_string(),
                label: node.name.clone(),
                bounds_norm: norm,
                metadata: json!({
                    "selected": q.selection.contains(&node_id),
                    "locked": node.locked,
                    "pageId": q.page_id.0,
                }),
            });
        }
    }
    for &child in &node.children {
        collect_node_hits(q, child, depth + 1, hits);
    }
}

pub fn hit_test_session(
    session: &Session,
    panel_slice: PanelSlice,
    query: &HitTestBox,
) -> HitTestResult {
    let bbox_norm = [query.x, query.y, query.width, query.height];
    let mut hits = Vec::new();
    if let Ok(ds) = session.ds() {
        let page_rect = ds
            .doc
            .page_content_bounds(ds.page)
            .map(|r| [r.x0, r.y0, r.width(), r.height()])
            .unwrap_or([0.0, 0.0, 1024.0, 768.0]);
        let q = NodeHitQuery {
            doc: &ds.doc,
            selection: &ds.selection,
            page_id: ds.page,
            page_rect,
            query_bbox: bbox_norm,
        };
        collect_node_hits(&q, ds.page, 0, &mut hits);
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: query.panel_slice.unwrap_or(panel_slice),
        bbox_norm,
        hits,
    }
}

pub fn build_readback_receipt(
    session: &Session,
    verb: &str,
    is_home: bool,
) -> ReadbackVerifiedReceipt {
    let mut failing = Vec::new();
    let mut revision = 0u64;
    let mut digest_seed = format!("{ENGINE_ID}:{verb}:home={is_home}");
    match session.ds() {
        Ok(ds) => {
            revision = ds.revision;
            if !ds.doc.pages.contains(&ds.page) {
                failing.push("active_page_missing".to_string());
            }
            if ds.doc.node(ds.page).is_none() {
                failing.push("active_page_node_missing".to_string());
            }
            if ds.selection.iter().any(|id| ds.doc.node(*id).is_none()) {
                failing.push("dangling_selection_node".to_string());
            }
            digest_seed.push_str(&format!(
                ":rev={}:page={}:nodes={}:sel={}",
                ds.revision,
                ds.page.0,
                ds.doc.nodes().count(),
                ds.selection.len()
            ));
        }
        Err(_) => {
            if !is_home && matches!(verb, "edit" | "export" | "save" | "check") {
                failing.push("no_active_document".to_string());
            }
        }
    }
    let checksum_sha256 = Some(sha256_hex(digest_seed.as_bytes()));
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision,
        checksum_sha256,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let b = i * 4;
            w[i] = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for (dst, add) in h.iter_mut().zip(vals) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{word:08x}");
    }
    out
}
