//! Fogbreak Design in the browser (wasm32): `<canvas data-host="page">` host over full `FigApp`.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

#[cfg(target_arch = "wasm32")]
pub mod host_bridge;
#[cfg(target_arch = "wasm32")]
pub mod kept;
#[cfg(target_arch = "wasm32")]
pub mod local_fonts;
#[cfg(target_arch = "wasm32")]
pub mod mount;
#[cfg(target_arch = "wasm32")]
pub mod pasted;
#[cfg(target_arch = "wasm32")]
pub mod recovery;
pub mod theme;

#[cfg(target_arch = "wasm32")]
pub use mount::mount_canvas;

#[cfg(target_arch = "wasm32")]
pub(crate) mod web {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use fogbreak_craft_mount::MountOptions;
    use wasm_bindgen::JsCast as _;

    use crate::{host_bridge, mount, recovery, theme};

    const LOADING_ID: &str = "fogbreak_loading";
    const STOPPED_ID: &str = "fogbreak_stopped";
    const RECOVERY_KEY: &str = "fogbreak-fig.recovery";
    const REVOKE_DOWNLOAD_MS: i32 = 40_000;
    const PICKER_FOCUS_SETTLE_MS: i32 = 1_000;

    pub fn run() {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        keep_unsaved_on_panic();
        let dark = theme::initial_dark_mode();
        theme::sync_document_theme(dark);

        wasm_bindgen_futures::spawn_local(async move {
            let Some(canvas) = host_bridge::find_page_canvas() else {
                // Multi-mount mode: host will invoke `mount_canvas(canvas, opts)` explicitly.
                return;
            };
            let canvas_for_err = canvas.clone();
            let opts = MountOptions {
                engine_id: host_bridge::ENGINE_ID.to_string(),
                dark,
                ..MountOptions::default()
            };
            let started = mount::mount_with_options(canvas, opts).await.map(|_| ());
            finish_boot(&canvas_for_err, started);
        });
    }

    fn finish_boot(
        canvas: &web_sys::HtmlCanvasElement,
        started: Result<(), wasm_bindgen::JsValue>,
    ) {
        let msg = started.as_ref().err().map(|e| format!("{e:?}"));
        if let Some(el) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(LOADING_ID))
        {
            match &msg {
                None => el.remove(),
                Some(err) => el.set_text_content(Some(&format!("Failed to start: {err}"))),
            }
        }
        if let Some(err) = msg {
            host_bridge::emit_failed(canvas, &err);
        }
    }

    fn keep_unsaved_on_panic() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            ONCE.call_once(|| {
                let (unsaved, files) = mount::UNSAVED.with(|u| {
                    u.try_borrow()
                        .map(|u| (u.count(), u.files()))
                        .unwrap_or_default()
                });
                let kept = local_storage().map_or(0, |s| {
                    recovery::store(files, |v| s.set_item(RECOVERY_KEY, v).is_ok())
                });
                show_stopped(&figcraft_ui_egui::browser_stopped(unsaved, kept));
            });
        }));
    }

    fn show_stopped(text: &str) {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let (Ok(el), Some(body)) = (document.create_element("div"), document.body()) else {
            return;
        };
        el.set_id(STOPPED_ID);
        el.set_text_content(Some(text));
        let _ = body.append_child(&el);
    }

    pub(crate) fn local_storage() -> Option<web_sys::Storage> {
        web_sys::window().and_then(|w| w.local_storage().ok().flatten())
    }

    fn query() -> String {
        web_sys::window()
            .and_then(|w| w.location().search().ok())
            .unwrap_or_default()
    }

    pub(crate) fn query_param(key: &str) -> Option<String> {
        web_sys::UrlSearchParams::new_with_str(&query())
            .ok()?
            .get(key)
    }

    pub(crate) fn join_invite_from_hash() -> Option<String> {
        let hash = web_sys::window()?.location().hash().ok()?;
        let rest = hash.strip_prefix("#join=")?;
        let decoded = js_sys::decode_uri_component(rest)
            .ok()
            .and_then(|s| s.as_string())
            .unwrap_or_else(|| rest.to_string());
        (!decoded.is_empty()).then_some(decoded)
    }

    pub(crate) async fn pick_file(
        accept: &str,
    ) -> Result<Option<Result<(String, Vec<u8>), String>>, wasm_bindgen::JsValue> {
        let window = web_sys::window().ok_or("no window")?;
        let document = window.document().ok_or("no document")?;
        let body = document.body().ok_or("no body")?;
        let input: web_sys::HtmlInputElement = document.create_element("input")?.dyn_into()?;
        input.set_type("file");
        input.set_accept(accept);
        input.set_hidden(true);
        body.append_child(&input)?;
        let (closed, picker) = PickerClosed::new(&window, input.clone());
        input.click();
        let result = wasm_bindgen_futures::JsFuture::from(closed).await;
        let file = input.files().and_then(|files| files.get(0));
        drop(picker);
        result?;
        let Some(file) = file else { return Ok(None) };
        Ok(Some(
            read_file(&file).await.map(|bytes| (file.name(), bytes)),
        ))
    }

    pub(crate) async fn read_file(file: &web_sys::File) -> Result<Vec<u8>, String> {
        let name = file.name();
        figcraft_ui_egui::browser_can_read(&name, file.size())?;
        match wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
            Ok(buffer) => Ok(js_sys::Uint8Array::new(&buffer).to_vec()),
            Err(e) => {
                log::error!("couldn't read {name}: {e:?}");
                Err(figcraft_ui_egui::unreadable(&name))
            }
        }
    }

    struct PickerClosed {
        window: web_sys::Window,
        input: web_sys::HtmlInputElement,
        _settle: wasm_bindgen::closure::Closure<dyn FnMut()>,
        on_focus: wasm_bindgen::closure::Closure<dyn FnMut()>,
        timer: Rc<Cell<Option<i32>>>,
    }

    impl PickerClosed {
        fn new(window: &web_sys::Window, input: web_sys::HtmlInputElement) -> (js_sys::Promise, Self) {
            let resolve = Rc::new(RefCell::new(None::<js_sys::Function>));
            let slot = resolve.clone();
            let closed = js_sys::Promise::new(&mut |res, _rej| *slot.borrow_mut() = Some(res));
            let settle = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
                if let Some(res) = resolve.borrow_mut().take() {
                    let _ = res.call0(&wasm_bindgen::JsValue::NULL);
                }
            });
            let _ = input
                .add_event_listener_with_callback("change", settle.as_ref().unchecked_ref());
            let _ = input
                .add_event_listener_with_callback("cancel", settle.as_ref().unchecked_ref());
            let timer = Rc::new(Cell::new(None));
            let (w, t, f) = (
                window.clone(),
                timer.clone(),
                settle
                    .as_ref()
                    .unchecked_ref::<js_sys::Function>()
                    .clone(),
            );
            let on_focus = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
                if t.get().is_none() {
                    t.set(
                        w.set_timeout_with_callback_and_timeout_and_arguments_0(
                            &f,
                            PICKER_FOCUS_SETTLE_MS,
                        )
                        .ok(),
                    );
                }
            });
            let _ = window
                .add_event_listener_with_callback("focus", on_focus.as_ref().unchecked_ref());
            let _ = REVOKE_DOWNLOAD_MS;
            (
                closed,
                Self {
                    window: window.clone(),
                    input,
                    _settle: settle,
                    on_focus,
                    timer,
                },
            )
        }
    }

    impl Drop for PickerClosed {
        fn drop(&mut self) {
            if let Some(t) = self.timer.take() {
                self.window.clear_timeout_with_handle(t);
            }
            let _ = self
                .window
                .remove_event_listener_with_callback("focus", self.on_focus.as_ref().unchecked_ref());
            self.input.remove();
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-fig targets wasm32; build with `trunk build --release` inside fogbreak-overlay/");
}
