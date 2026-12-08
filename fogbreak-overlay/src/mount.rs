//! Multi-mount `mount_canvas` entrypoint, `SliceApp` views, and `WgpuSetup::Existing` host for `fogbreak-fig`.
#![cfg(target_arch = "wasm32")]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use figcraft_engine::Session;
use figcraft_ui_egui::{ControlRequest, FigApp, LeftTab, MobilePanel, RightTab, Services, TitleBar};
use fogbreak_craft_mount::{
    HitTestBox, HitTestResult, MountHandleRecord, MountOptions, MountRegistry, PanelSlice,
    REQUIRES_COOP_COEP, ReadbackVerifiedReceipt, SliceApp, ViewportInputMap, WgpuSetupMode,
};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use web_sys::HtmlCanvasElement;

use crate::{host_bridge, kept, local_fonts, pasted, recovery, theme};

const NAME_KEY: &str = "fogbreak-fig.userName";
const RECOVERY_KEY: &str = "fogbreak-fig.recovery";

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

pub struct SharedFigState {
    pub fig: FigApp,
    pub actions: host_bridge::ActionQueue,
    pub control_pending: Rc<RefCell<Vec<ControlRequest>>>,
    pub dark_state: Arc<Mutex<bool>>,
    pub next_id: Rc<Cell<u64>>,
    pub last_dirty: Option<bool>,
    pub slice_worker: Option<figcraft_ui_egui::canvas::render_worker::Worker>,
    pub primary_canvas: HtmlCanvasElement,
    pub host_obj: Option<js_sys::Object>,
    pub logic_owner_handle: Option<String>,
}

struct SliceEntry {
    canvas: HtmlCanvasElement,
    panel_slice: PanelSlice,
    embedded_chrome: bool,
    dark: bool,
    input_map: ViewportInputMap,
    runner: eframe::WebRunner,
    egui_ctx: Option<egui::Context>,
    parked: bool,
    disposed: bool,
}

thread_local! {
    static SHARED_STATE: RefCell<Option<Rc<RefCell<SharedFigState>>>> = const { RefCell::new(None) };
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static REGISTRY: RefCell<MountRegistry> = RefCell::new(MountRegistry::default());
    static SLICES: RefCell<HashMap<String, Rc<RefCell<SliceEntry>>>> = RefCell::new(HashMap::new());
    pub(crate) static UNSAVED: RefCell<recovery::Unsaved> = RefCell::default();
}

pub fn normalize_mount_options(opts: &JsValue) -> MountOptions {
    let raw = host_bridge::json_from_js(opts);
    let mut normalized = serde_json::Map::new();
    if let Some(obj) = raw.as_object() {
        for (k, v) in obj {
            normalized.insert(k.clone(), v.clone());
        }
        copy_if_present(obj, &mut normalized, "panelSlice", "panel_slice");
        copy_if_present(obj, &mut normalized, "embeddedChrome", "embedded_chrome");
        copy_if_present(obj, &mut normalized, "devicePixelRatio", "device_pixel_ratio");
        copy_if_present(obj, &mut normalized, "viewportId", "viewport_id");
        copy_if_present(
            obj,
            &mut normalized,
            "wgpuExistingHandle",
            "wgpu_existing_handle",
        );
        copy_if_present(obj, &mut normalized, "audioHostId", "audio_host_id");
        copy_if_present(
            obj,
            &mut normalized,
            "audioSampleRateHz",
            "audio_sample_rate_hz",
        );
        copy_if_present(obj, &mut normalized, "engineId", "engine_id");
        if !normalized.contains_key("dark") {
            let dark = obj
                .get("theme")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("dark"))
                .unwrap_or_else(theme::initial_dark_mode);
            normalized.insert("dark".to_string(), json!(dark));
        }
    } else {
        normalized.insert("dark".to_string(), json!(theme::initial_dark_mode()));
    }
    normalized.insert("engine_id".to_string(), json!(host_bridge::ENGINE_ID));
    MountOptions::from_json(&Value::Object(normalized))
}

fn copy_if_present(
    src: &serde_json::Map<String, Value>,
    dst: &mut serde_json::Map<String, Value>,
    camel: &str,
    snake: &str,
) {
    if !dst.contains_key(snake)
        && let Some(val) = src.get(camel)
    {
        dst.insert(snake.to_string(), val.clone());
    }
}

async fn ensure_existing_wgpu(
    canvas: &HtmlCanvasElement,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    if let Some(cached) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(cached);
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL,
        flags: eframe::wgpu::InstanceFlags::from_build_config().with_env(),
        backend_options: eframe::wgpu::BackendOptions::from_env_or_default(),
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
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let max_tex = 8192.min(adapter.limits().max_texture_dimension_2d);
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: max_tex,
        ..base_limits
    };
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-fig-wgpu-device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    let existing = eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|cell| {
        *cell.borrow_mut() = Some(existing.clone());
    });
    Ok(existing)
}

fn web_options_existing(existing: eframe::egui_wgpu::WgpuSetupExisting) -> eframe::WebOptions {
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);
    options
}

pub struct FigSliceApp {
    handle_id: String,
    shared: Rc<RefCell<SharedFigState>>,
    entry: Rc<RefCell<SliceEntry>>,
    fonts_ready_local: bool,
}

impl SliceApp for FigSliceApp {
    fn engine_id(&self) -> &'static str {
        host_bridge::ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.entry.borrow().panel_slice
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        let mut entry = self.entry.borrow_mut();
        entry.panel_slice = slice;
        entry.input_map.panel_slice = slice;
    }

    fn embedded_chrome(&self) -> bool {
        self.entry.borrow().embedded_chrome
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.entry.borrow_mut().embedded_chrome = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        let slice = self.panel_slice();
        let state = self.shared.borrow();
        host_bridge::hit_test_session(&state.fig.session, slice, query)
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        let state = self.shared.borrow();
        host_bridge::build_readback_receipt(&state.fig.session, verb, state.fig.ui.home)
    }
}

impl FigSliceApp {
    fn is_active_logic_owner(&self) -> bool {
        let mut state = self.shared.borrow_mut();
        match &state.logic_owner_handle {
            Some(owner) if owner == &self.handle_id => true,
            Some(owner) => {
                let owner_alive = REGISTRY.with(|r| {
                    r.borrow()
                        .get(owner)
                        .is_some_and(|rec| {
                            rec.state == fogbreak_craft_mount::MountLifecycleState::Mounted
                        })
                });
                if !owner_alive {
                    state.logic_owner_handle = Some(self.handle_id.clone());
                    true
                } else {
                    false
                }
            }
            None => {
                state.logic_owner_handle = Some(self.handle_id.clone());
                true
            }
        }
    }

    fn ensure_slice_theme(&mut self, ctx: &egui::Context, dark: bool) {
        if !self.fonts_ready_local {
            self.fonts_ready_local = true;
            figcraft_ui_egui::framework::install_headless(ctx);
            figcraft_ui_egui::theme::install_fonts(ctx, false, 0);
        }
        let tokens = if dark {
            figcraft_ui_egui::theme::Tokens::dark()
        } else {
            figcraft_ui_egui::theme::Tokens::light()
        };
        figcraft_ui_egui::theme::apply(ctx, tokens);
        theme::apply_palette(ctx, dark);
    }
}

impl eframe::App for FigSliceApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (parked, disposed, dark) = {
            let entry = self.entry.borrow();
            (entry.parked, entry.disposed, entry.dark)
        };
        if parked || disposed {
            return;
        }
        if !self.is_active_logic_owner() {
            return;
        }
        let mut state = self.shared.borrow_mut();
        let SharedFigState {
            fig,
            actions,
            control_pending,
            dark_state,
            last_dirty,
            primary_canvas,
            ..
        } = &mut *state;
        let _ = dark;
        UNSAVED.with(|u| u.try_borrow_mut().map(|mut u| u.follow(&fig.session)).ok());
        host_bridge::process_actions(fig, ctx, primary_canvas, actions, dark_state);
        let drained = std::mem::take(&mut *control_pending.borrow_mut());
        let slice = self.entry.borrow().panel_slice;
        for req in drained {
            match req.method.as_str() {
                "selection.hitTest" => {
                    let query = host_bridge::parse_hit_test_box(&req.params, slice);
                    let result = host_bridge::hit_test_session(&fig.session, slice, &query);
                    let _ = req.reply.send(figcraft_ui_egui::ControlReply {
                        id: req.id,
                        result: serde_json::to_value(result).map_err(|e| e.to_string()),
                    });
                }
                "beforeStop.readbackReceipt" => {
                    let verb = req
                        .params
                        .get("verb")
                        .and_then(Value::as_str)
                        .unwrap_or("check");
                    let receipt = host_bridge::build_readback_receipt(
                        &fig.session,
                        verb,
                        fig.ui.home,
                    );
                    let _ = req.reply.send(figcraft_ui_egui::ControlReply {
                        id: req.id,
                        result: serde_json::to_value(receipt).map_err(|e| e.to_string()),
                    });
                }
                _ => fig.control_queue.push(req),
            }
        }
        figcraft_ui_egui::windows::guard(fig, ctx, |f| f.background_tick(ctx));
        let active_dark = *dark_state.lock().unwrap_or_else(|e| e.into_inner());
        theme::apply_palette(ctx, active_dark);
        let dirty = fig.session.docs.iter().any(|d| d.is_dirty());
        host_bridge::emit_dirty(primary_canvas, dirty, last_dirty);
        fig.close_path(ctx);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let (parked, disposed) = {
            let entry = self.entry.borrow();
            (entry.parked, entry.disposed)
        };
        if parked || disposed {
            return;
        }
        let mut state = self.shared.borrow_mut();
        state.fig.before_input(ctx);
        let events = figcraft_ui_egui::windows::take_input(&mut state.fig, raw_input.viewport_id);
        raw_input.events.extend(events);
        pasted::begin_frame(&mut state.fig, raw_input, ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (parked, disposed, slice, embedded) = {
            let entry = self.entry.borrow();
            (
                entry.parked,
                entry.disposed,
                entry.panel_slice,
                entry.embedded_chrome,
            )
        };
        if parked || disposed {
            return;
        }
        let ctx = ui.ctx().clone();
        let dark = {
            let state = self.shared.borrow();
            *state.dark_state.lock().unwrap_or_else(|e| e.into_inner())
        };
        self.ensure_slice_theme(&ctx, dark);

        let mut state = self.shared.borrow_mut();
        let queued = std::mem::take(&mut *state.control_pending.borrow_mut());
        state.fig.control_queue.extend(queued);

        if theme::chrome_policy(embedded).suppress_native_menus() {
            state.fig.ui.main_menu = false;
            state.fig.ui.title_bar = TitleBar::Native;
        }

        match slice {
            PanelSlice::Full => {
                state.fig.ui(ui);
            }
            PanelSlice::Viewport => {
                figcraft_ui_egui::control::drain(&mut state.fig, &ctx);
                let bg = if dark {
                    theme::MONTEREY_SHALE
                } else {
                    theme::CARMEL_STONE
                };
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        if state.fig.session.ds().is_err() {
                            figcraft_ui_egui::home::show(&mut state.fig, ui);
                        } else {
                            let mut worker = state.slice_worker.take().unwrap_or_else(|| {
                                figcraft_ui_egui::canvas::render_worker::Worker::new(ctx.clone())
                            });
                            figcraft_ui_egui::canvas::show(&mut state.fig, ui, &mut worker);
                            state.slice_worker = Some(worker);
                        }
                    });
            }
            PanelSlice::Layers | PanelSlice::Outliner => {
                let prev_tab = state.fig.ui.left_tab;
                let prev_pages = state.fig.ui.pages_open;
                let prev_collapsed = state.fig.ui.left_collapsed;
                let prev_mobile = state.fig.ui.mobile_panel;
                let prev_width = state.fig.ui.left_width;
                state.fig.ui.left_tab = LeftTab::File;
                state.fig.ui.pages_open = matches!(slice, PanelSlice::Outliner);
                state.fig.ui.left_collapsed = false;
                state.fig.ui.mobile_panel = Some(MobilePanel::Left);
                state.fig.ui.left_width = ui.available_width().clamp(200.0, 560.0);
                state.fig.ui(ui);
                state.fig.ui.left_tab = prev_tab;
                state.fig.ui.pages_open = prev_pages;
                state.fig.ui.left_collapsed = prev_collapsed;
                state.fig.ui.mobile_panel = prev_mobile;
                state.fig.ui.left_width = prev_width;
            }
            PanelSlice::Inspector => {
                let prev_tab = state.fig.ui.right_tab;
                let prev_collapsed = state.fig.ui.left_collapsed;
                let prev_mobile = state.fig.ui.mobile_panel;
                let prev_width = state.fig.ui.right_width;
                state.fig.ui.right_tab = RightTab::Design;
                state.fig.ui.left_collapsed = true;
                state.fig.ui.mobile_panel = Some(MobilePanel::Right);
                state.fig.ui.right_width = ui.available_width().clamp(200.0, 560.0);
                state.fig.ui(ui);
                state.fig.ui.right_tab = prev_tab;
                state.fig.ui.left_collapsed = prev_collapsed;
                state.fig.ui.mobile_panel = prev_mobile;
                state.fig.ui.right_width = prev_width;
            }
            PanelSlice::Toolbar => {
                figcraft_ui_egui::control::drain(&mut state.fig, &ctx);
                let bg = if dark {
                    theme::MONTEREY_SHALE
                } else {
                    theme::CARMEL_STONE
                };
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        if state.fig.canvas.rect.width() <= 0.0 {
                            state.fig.canvas.rect = ui.available_rect_before_wrap();
                        }
                        figcraft_ui_egui::toolbar::show(&mut state.fig, ui);
                    });
            }
            _ => {
                state.fig.ui(ui);
            }
        }

        let active_dark = *state.dark_state.lock().unwrap_or_else(|e| e.into_inner());
        theme::apply_palette(ui.ctx(), active_dark);
        local_fonts::load_wanted(ui.ctx());
        if local_fonts::take_loaded() {
            state.fig.run("text.refit", json!({}));
        }
    }
}

struct WebServices {
    reduce_motion: Option<web_sys::MediaQueryList>,
    ctx: egui::Context,
    canvas: HtmlCanvasElement,
}

impl Services for WebServices {
    fn pick_open_contents(
        &mut self,
        _title: &str,
        exts: &[&str],
    ) -> Option<figcraft_ui_egui::ContentsFuture> {
        let accept = exts
            .iter()
            .map(|e| format!(".{e}"))
            .collect::<Vec<_>>()
            .join(",");
        Some(Box::pin(async move {
            crate::web::pick_file(&accept).await.unwrap_or_else(|e| {
                log::error!("couldn't open a file: {e:?}");
                None
            })
        }))
    }

    fn downloads(&self) -> bool {
        true
    }

    fn download(&mut self, name: &str, bytes: &[u8]) -> bool {
        host_bridge::deliver_save(&self.canvas, name, false, bytes);
        true
    }

    fn clipboard_set_text(&mut self, s: &str) {
        figcraft_ui_egui::egui_copy_text(&self.ctx, s);
    }

    fn clipboard_set_png(&mut self, w: u32, h: u32, rgba: &[u8]) {
        figcraft_ui_egui::egui_copy_png(&self.ctx, w, h, rgba);
    }

    fn clipboard_get_png(&mut self) -> Option<Vec<u8>> {
        pasted::take_png()
    }

    fn open_url(&mut self, url: &str) {
        if let Some(window) = web_sys::window() {
            let _ = window.open_with_url_and_target_and_features(
                url,
                "_blank",
                "noopener,noreferrer",
            );
        }
    }

    fn open_url_here(&mut self, url: &str) {
        if let Some(window) = web_sys::window() {
            let _ = window.location().set_href(url);
        }
    }

    fn reduce_motion(&self) -> bool {
        self.reduce_motion
            .as_ref()
            .is_some_and(web_sys::MediaQueryList::matches)
    }

    fn save_prefs(&mut self, prefs: &figcraft_engine::Prefs) {
        if let Some(Err(e)) =
            crate::web::local_storage().map(|s| s.set_item(NAME_KEY, &prefs.user_name))
        {
            log::warn!("couldn't keep your name: {e:?}");
        }
    }

    fn system_language(&self) -> Option<String> {
        web_sys::window().and_then(|w| w.navigator().language())
    }

    fn gamepad_held(&mut self) -> u32 {
        let Some(pads) = web_sys::window().and_then(|w| w.navigator().get_gamepads().ok()) else {
            return 0;
        };
        let mut held = 0;
        for pad in pads
            .iter()
            .filter_map(|p| p.dyn_into::<web_sys::Gamepad>().ok())
        {
            if pad.mapping() != web_sys::GamepadMappingType::Standard {
                continue;
            }
            for (i, b) in pad.buttons().iter().take(32).enumerate() {
                if b.dyn_into::<web_sys::GamepadButton>()
                    .is_ok_and(|b| b.pressed())
                {
                    held |= 1 << i;
                }
            }
        }
        held
    }

    fn can_ask_for_local_fonts(&self) -> bool {
        local_fonts::can_ask()
    }

    fn ask_for_local_fonts(&mut self) {
        local_fonts::ask(self.ctx.clone());
    }
}

fn build_primary_state(
    ctx: &egui::Context,
    canvas: &HtmlCanvasElement,
    opts: &MountOptions,
) -> Rc<RefCell<SharedFigState>> {
    if let Some(existing) = SHARED_STATE.with(|s| s.borrow().clone()) {
        return existing;
    }
    figcraft_ui_egui::framework::install_headless(ctx);
    let reduce_motion = web_sys::window()
        .and_then(|w| w.match_media("(prefers-reduced-motion: reduce)").ok())
        .flatten();
    let mut session = Session::new();
    session.prefs.theme = if opts.dark { "dark" } else { "light" }.to_string();
    kept::restore_name(
        &mut session,
        crate::web::local_storage().and_then(|s| s.get_item(NAME_KEY).ok().flatten()),
    );
    let recovered = restore_unsaved(&mut session);
    let net_ctx = ctx.clone();
    session.live.install(Box::new(figcraft_collab_net::NetLink::new(Arc::new(
        move || net_ctx.request_repaint(),
    ))));
    let mut fig = FigApp::new(
        session,
        Box::new(WebServices {
            reduce_motion,
            ctx: ctx.clone(),
            canvas: canvas.clone(),
        }),
    );
    fig.note_recovered(recovered);
    if let Err(e) = pasted::install(ctx.clone()) {
        log::error!("couldn't listen for pasted images: {e:?}");
    }
    if let Some(author) = crate::web::query_param("author")
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
    {
        let _ = fig
            .session
            .execute("pref.userName", &json!({ "name": author }));
    }
    if let Some(link) = crate::web::join_invite_from_hash() {
        figcraft_ui_egui::live::open_invite(&mut fig, &link);
    }
    fig.ui.dark = opts.dark;
    theme::sync_document_theme(opts.dark);
    theme::apply_palette(ctx, opts.dark);

    let control_pending: Rc<RefCell<Vec<ControlRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let actions = host_bridge::ActionQueue::default();
    let dark_state = Arc::new(Mutex::new(opts.dark));
    let next_id = Rc::new(Cell::new(0));
    let host_ctx = host_bridge::HostContext {
        canvas: canvas.clone(),
        ctx: ctx.clone(),
        control_pending: control_pending.clone(),
        actions: actions.clone(),
        dark_state: dark_state.clone(),
        next_id: next_id.clone(),
    };
    host_bridge::listen_open_and_theme(&host_ctx);
    let host_obj = host_bridge::install_host_rpc(&host_ctx);
    host_bridge::emit_ready(canvas);

    let shared = Rc::new(RefCell::new(SharedFigState {
        fig,
        actions,
        control_pending,
        dark_state,
        next_id,
        last_dirty: None,
        slice_worker: None,
        primary_canvas: canvas.clone(),
        host_obj: Some(host_obj),
        logic_owner_handle: None,
    }));
    SHARED_STATE.with(|s| {
        *s.borrow_mut() = Some(shared.clone());
    });
    shared
}

fn restore_unsaved(session: &mut Session) -> usize {
    let Some(storage) = crate::web::local_storage() else {
        return 0;
    };
    let kept = storage.get_item(RECOVERY_KEY).ok().flatten();
    let _ = storage.remove_item(RECOVERY_KEY);
    recovery::restore(session, kept)
}

fn apply_canvas_attributes(canvas: &HtmlCanvasElement, rec: &MountHandleRecord) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", host_bridge::ENGINE_ID);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-panel-slice", rec.panel_slice.as_str());
    let _ = canvas.set_attribute(
        "data-embedded-chrome",
        if rec.embedded_chrome { "true" } else { "false" },
    );
    let _ = canvas.set_attribute("data-handle-id", &rec.handle_id);
}

fn sync_handle_state(handle_obj: &js_sys::Object, state_str: &str) {
    let _ = js_sys::Reflect::set(handle_obj, &"state".into(), &JsValue::from_str(state_str));
}

fn build_mount_handle(
    rec: &MountHandleRecord,
    shared: Rc<RefCell<SharedFigState>>,
    entry: Rc<RefCell<SliceEntry>>,
    host_ctx: host_bridge::HostContext,
) -> js_sys::Object {
    let handle = js_sys::Object::new();
    let handle_id = rec.handle_id.clone();
    let _ = js_sys::Reflect::set(&handle, &"handleId".into(), &handle_id.clone().into());
    let _ = js_sys::Reflect::set(&handle, &"engineId".into(), &host_bridge::ENGINE_ID.into());
    let _ = js_sys::Reflect::set(
        &handle,
        &"panelSlice".into(),
        &rec.panel_slice.as_str().into(),
    );
    let _ = js_sys::Reflect::set(&handle, &"state".into(), &"mounted".into());
    let _ = js_sys::Reflect::set(&handle, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(
        &handle,
        &"requiresCoopCoep".into(),
        &JsValue::from_bool(REQUIRES_COOP_COEP),
    );
    let _ = js_sys::Reflect::set(
        &handle,
        &"embeddedChrome".into(),
        &JsValue::from_bool(rec.embedded_chrome),
    );
    if let Some(host_obj) = &shared.borrow().host_obj {
        let _ = js_sys::Reflect::set(&handle, &"wasmHost".into(), host_obj);
    }

    // park() -> Promise<void>
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let shared_c = shared.clone();
        let cb = Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            REGISTRY.with(|r| {
                r.borrow_mut().park(&h_id);
            });
            let canvas = {
                let mut e = entry_c.borrow_mut();
                e.parked = true;
                e.runner.destroy();
                e.canvas.clone()
            };
            {
                let mut st = shared_c.borrow_mut();
                if st.logic_owner_handle.as_deref() == Some(&h_id) {
                    st.logic_owner_handle = None;
                }
            }
            sync_handle_state(&handle_c, "parked");
            host_bridge::emit_lifecycle(&canvas, "parked", &json!({ "handleId": h_id }));
            wasm_bindgen_futures::future_to_promise(async { Ok(JsValue::UNDEFINED) })
        });
        let _ = js_sys::Reflect::set(&handle, &"park".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // resume(canvas?) -> Promise<void>
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let shared_c = shared.clone();
        let cb = Closure::<dyn FnMut(JsValue) -> js_sys::Promise>::new(move |canvas_arg: JsValue| {
            let h_id = h_id.clone();
            let entry_c = entry_c.clone();
            let handle_c = handle_c.clone();
            let shared_c = shared_c.clone();
            wasm_bindgen_futures::future_to_promise(async move {
                let next_canvas = canvas_arg
                    .dyn_into::<HtmlCanvasElement>()
                    .unwrap_or_else(|_| entry_c.borrow().canvas.clone());
                let existing = ensure_existing_wgpu(&next_canvas)
                    .await
                    .map_err(|e| JsValue::from_str(&e))?;
                let options = web_options_existing(existing);
                let runner = eframe::WebRunner::new();
                let shared_for_app = shared_c.clone();
                let entry_for_app = entry_c.clone();
                let h_for_app = h_id.clone();
                {
                    let mut e = entry_c.borrow_mut();
                    e.canvas = next_canvas.clone();
                    e.parked = false;
                    e.disposed = false;
                    e.runner = runner.clone();
                }
                runner
                    .start(
                        next_canvas.clone(),
                        options,
                        Box::new(move |cc| {
                            entry_for_app.borrow_mut().egui_ctx = Some(cc.egui_ctx.clone());
                            Ok(Box::new(FigSliceApp {
                                handle_id: h_for_app,
                                shared: shared_for_app,
                                entry: entry_for_app,
                                fonts_ready_local: false,
                            }))
                        }),
                    )
                    .await?;
                REGISTRY.with(|r| {
                    r.borrow_mut().resume(&h_id);
                });
                sync_handle_state(&handle_c, "mounted");
                host_bridge::emit_lifecycle(
                    &next_canvas,
                    "resumed",
                    &json!({ "handleId": h_id }),
                );
                Ok(JsValue::UNDEFINED)
            })
        });
        let _ = js_sys::Reflect::set(&handle, &"resume".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // resize(widthPx, heightPx, devicePixelRatio?)
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let ctx_c = host_ctx.ctx.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue, JsValue)>::new(move |w: JsValue, h: JsValue, dpr: JsValue| {
            let width = w.as_f64().unwrap_or(0.0).max(1.0) as f32;
            let height = h.as_f64().unwrap_or(0.0).max(1.0) as f32;
            let pixel_ratio = dpr.as_f64().unwrap_or(1.0).max(0.5) as f32;
            REGISTRY.with(|r| {
                r.borrow_mut().resize(&h_id, width, height, pixel_ratio);
            });
            let mut e = entry_c.borrow_mut();
            e.input_map.width_px = width;
            e.input_map.height_px = height;
            e.input_map.dpr = pixel_ratio;
            e.canvas.set_width((width * pixel_ratio).round() as u32);
            e.canvas.set_height((height * pixel_ratio).round() as u32);
            if let Some(sctx) = &e.egui_ctx {
                sctx.request_repaint();
            }
            ctx_c.request_repaint();
        });
        let _ = js_sys::Reflect::set(&handle, &"resize".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // setPanelSlice(slice)
    {
        let h_id = handle_id.clone();
        let entry_c = entry.clone();
        let handle_c = handle.clone();
        let ctx_c = host_ctx.ctx.clone();
        let cb = Closure::<dyn FnMut(JsValue)>::new(move |slice_val: JsValue| {
            let raw = slice_val.as_string().unwrap_or_default();
            if let Some(slice) = PanelSlice::parse(&raw) {
                REGISTRY.with(|r| {
                    r.borrow_mut().set_panel_slice(&h_id, slice);
                });
                let mut e = entry_c.borrow_mut();
                e.panel_slice = slice;
                e.input_map.panel_slice = slice;
                let _ = e.canvas.set_attribute("data-panel-slice", slice.as_str());
                let _ = js_sys::Reflect::set(
                    &handle_c,
                    &"panelSlice".into(),
                    &slice.as_str().into(),
                );
                if let Some(sctx) = &e.egui_ctx {
                    sctx.request_repaint();
                }
                ctx_c.request_repaint();
            }
        });
        let _ = js_sys::Reflect::set(
            &handle,
            &"setPanelSlice".into(),
            cb.as_ref().unchecked_ref(),
        );
        cb.forget();
    }

    // execute(command, params?) -> Promise<any>
    {
        let h_ctx = host_ctx.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(
            move |cmd_val: JsValue, params_val: JsValue| {
                let h_ctx = h_ctx.clone();
                let cmd = cmd_val.as_string().unwrap_or_default();
                let params = host_bridge::json_from_js(&params_val);
                wasm_bindgen_futures::future_to_promise(async move {
                    let res = host_bridge::send_control(
                        &h_ctx,
                        "engine.execute",
                        json!({ "command": cmd, "params": params }),
                    )
                    .await;
                    Ok(host_bridge::js_from_json(&res))
                })
            },
        );
        let _ = js_sys::Reflect::set(&handle, &"execute".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // rpc(method, params?) -> Promise<any>
    {
        let h_ctx = host_ctx.clone();
        let shared_c = shared.clone();
        let entry_c = entry.clone();
        let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(
            move |method_val: JsValue, params_val: JsValue| {
                let h_ctx = h_ctx.clone();
                let shared_c = shared_c.clone();
                let entry_c = entry_c.clone();
                let method = method_val.as_string().unwrap_or_default();
                let params = host_bridge::json_from_js(&params_val);
                wasm_bindgen_futures::future_to_promise(async move {
                    let out = match method.as_str() {
                        "selection.hitTest" => {
                            let slice = entry_c.borrow().panel_slice;
                            let query = host_bridge::parse_hit_test_box(&params, slice);
                            let st = shared_c.borrow();
                            let result = host_bridge::hit_test_session(
                                &st.fig.session,
                                slice,
                                &query,
                            );
                            json!({ "ok": true, "result": result })
                        }
                        "beforeStop.readbackReceipt" => {
                            let verb = params
                                .get("verb")
                                .and_then(Value::as_str)
                                .unwrap_or("check");
                            let st = shared_c.borrow();
                            let receipt = host_bridge::build_readback_receipt(
                                &st.fig.session,
                                verb,
                                st.fig.ui.home,
                            );
                            json!({ "ok": true, "result": receipt })
                        }
                        _ => host_bridge::run_request(h_ctx, method, params).await,
                    };
                    Ok(host_bridge::js_from_json(&out))
                })
            },
        );
        let _ = js_sys::Reflect::set(&handle, &"rpc".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // dispose() -> Promise<void>
    {
        let h_id = handle_id;
        let entry_c = entry;
        let handle_c = handle.clone();
        let shared_c = shared;
        let cb = Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            REGISTRY.with(|r| {
                r.borrow_mut().dispose(&h_id);
            });
            let canvas = {
                let mut e = entry_c.borrow_mut();
                e.disposed = true;
                e.parked = true;
                e.runner.destroy();
                e.canvas.clone()
            };
            {
                let mut st = shared_c.borrow_mut();
                if st.logic_owner_handle.as_deref() == Some(&h_id) {
                    st.logic_owner_handle = None;
                }
            }
            SLICES.with(|s| {
                s.borrow_mut().remove(&h_id);
            });
            sync_handle_state(&handle_c, "disposed");
            host_bridge::emit_lifecycle(&canvas, "disposed", &json!({ "handleId": h_id }));
            wasm_bindgen_futures::future_to_promise(async { Ok(JsValue::UNDEFINED) })
        });
        let _ = js_sys::Reflect::set(&handle, &"dispose".into(), cb.as_ref().unchecked_ref());
        cb.forget();
    }

    handle
}

pub async fn mount_with_options(
    canvas: HtmlCanvasElement,
    mut opts: MountOptions,
) -> Result<JsValue, JsValue> {
    opts.engine_id = host_bridge::ENGINE_ID.to_string();
    let rec = REGISTRY.with(|r| r.borrow_mut().mount(&opts));
    if rec.wgpu_mode != WgpuSetupMode::Existing {
        return Err(JsValue::from_str("only WgpuSetup::Existing is permitted"));
    }
    apply_canvas_attributes(&canvas, &rec);
    let existing = ensure_existing_wgpu(&canvas)
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let web_opts = web_options_existing(existing);
    let runner = eframe::WebRunner::new();

    let input_map = ViewportInputMap {
        viewport_id: opts.viewport_id.clone(),
        panel_slice: rec.panel_slice,
        width_px: canvas.client_width().max(1) as f32,
        height_px: canvas.client_height().max(1) as f32,
        dpr: opts.device_pixel_ratio.max(0.5),
        focused: true,
    };
    let entry = Rc::new(RefCell::new(SliceEntry {
        canvas: canvas.clone(),
        panel_slice: rec.panel_slice,
        embedded_chrome: rec.embedded_chrome,
        dark: opts.dark,
        input_map,
        runner: runner.clone(),
        egui_ctx: None,
        parked: false,
        disposed: false,
    }));
    SLICES.with(|s| {
        s.borrow_mut().insert(rec.handle_id.clone(), entry.clone());
    });

    let shared_slot: Rc<RefCell<Option<Rc<RefCell<SharedFigState>>>>> =
        Rc::new(RefCell::new(None));
    let ctx_slot: Rc<RefCell<Option<egui::Context>>> = Rc::new(RefCell::new(None));
    let shared_slot_c = shared_slot.clone();
    let ctx_slot_c = ctx_slot.clone();
    let entry_for_app = entry.clone();
    let canvas_for_app = canvas.clone();
    let opts_for_app = opts.clone();
    let h_id_for_app = rec.handle_id.clone();

    runner
        .start(
            canvas.clone(),
            web_opts,
            Box::new(move |cc| {
                let shared = build_primary_state(&cc.egui_ctx, &canvas_for_app, &opts_for_app);
                *shared_slot_c.borrow_mut() = Some(shared.clone());
                *ctx_slot_c.borrow_mut() = Some(cc.egui_ctx.clone());
                entry_for_app.borrow_mut().egui_ctx = Some(cc.egui_ctx.clone());
                Ok(Box::new(FigSliceApp {
                    handle_id: h_id_for_app,
                    shared,
                    entry: entry_for_app,
                    fonts_ready_local: false,
                }))
            }),
        )
        .await?;

    let shared = shared_slot
        .borrow()
        .clone()
        .or_else(|| SHARED_STATE.with(|s| s.borrow().clone()))
        .ok_or_else(|| JsValue::from_str("failed to initialize shared FigApp state"))?;
    let ctx = ctx_slot
        .borrow()
        .clone()
        .unwrap_or_default();
    let host_ctx = {
        let st = shared.borrow();
        host_bridge::HostContext {
            canvas: canvas.clone(),
            ctx,
            control_pending: st.control_pending.clone(),
            actions: st.actions.clone(),
            dark_state: st.dark_state.clone(),
            next_id: st.next_id.clone(),
        }
    };
    Ok(build_mount_handle(&rec, shared, entry, host_ctx).into())
}

#[wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    let parsed = normalize_mount_options(&opts);
    wasm_bindgen_futures::future_to_promise(async move {
        mount_with_options(canvas, parsed).await
    })
}
