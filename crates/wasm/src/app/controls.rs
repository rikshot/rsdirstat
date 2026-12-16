use super::dom::{delegated_attribute, listen, log_error, set_hidden, with_app};
use super::network::fetch_volumes;
use super::*;
use crate::logic::{filter_message, treemap_label};

impl TreemapApp {
    pub(super) fn install_event_listeners(&self) -> Result<(), JsValue> {
        let canvas = &self.surface.canvas;
        listen(canvas, "mousemove", |app, event: MouseEvent| {
            app.handle_mousemove(event)
        })?;
        listen(canvas, "mouseleave", |app, _: Event| app.handle_mouseleave())?;
        listen(canvas, "click", |app, event: MouseEvent| app.handle_canvas_click(event))?;
        listen(canvas, "contextmenu", |app, event: MouseEvent| {
            event.prevent_default();
            app.handle_context_menu(event)
        })?;
        // The keyboard's way out of a folder, as clicking its parent's crumb is the pointer's.
        listen(canvas, "keydown", |app, event: web_sys::KeyboardEvent| {
            if !matches!(event.key().as_str(), "Escape" | "Backspace") {
                return Ok(());
            }
            event.prevent_default();
            app.navigate_up()
        })?;
        listen(&self.window, "resize", |app, _: Event| app.handle_resize())?;

        let chrome = &self.chrome;
        listen(&chrome.breadcrumb_bar, "click", |app, event: Event| {
            app.handle_breadcrumb_event(event)
        })?;
        // One delegated listener on the picker grid, not a closure per volume card: each refresh
        // replaces the cards, and their closures would have to be kept and dropped with them.
        listen(&chrome.picker_grid, "click", |app, event: Event| {
            app.handle_picker_event(event)
        })?;
        // A card takes Enter and Space too, as a button does, so the picker works from the keyboard.
        listen(&chrome.picker_grid, "keydown", |app, event: web_sys::KeyboardEvent| {
            if !matches!(event.key().as_str(), "Enter" | " ") {
                return Ok(());
            }
            event.prevent_default();
            app.handle_picker_event(event.into())
        })?;
        listen(&chrome.depth_select, "change", |app, _: Event| {
            app.handle_depth_change()
        })?;
        listen(&chrome.color_mode_select, "change", |app, _: Event| {
            app.handle_color_mode_change()
        })?;
        for input in [
            &chrome.filter_ext_input,
            &chrome.filter_name_input,
            &chrome.filter_min_input,
        ] {
            // While typing, once the typing pauses; at once when the field is committed (Enter, or
            // leaving it), which is a send the debounce would only have held back. Not on `change`:
            // a number field fires that for every step of its arrow keys and spin buttons too.
            listen(input, "input", |app, _: Event| app.schedule_filter_send())?;
            listen(input, "keydown", |app, event: web_sys::KeyboardEvent| {
                if event.key() != "Enter" || event.is_composing() {
                    return Ok(());
                }
                app.flush_filter_send()
            })?;
            listen(input, "blur", |app, _: Event| app.flush_filter_send())?;
        }
        listen(&chrome.filter_min_unit_select, "change", |app, _: Event| {
            app.send_filter_now()
        })?;
        listen(&chrome.filter_clear_button, "click", |app, _: Event| app.clear_filter())?;
        listen(&chrome.rescan_button, "click", |app, _: Event| {
            app.send_message(ClientMessage::Rescan)
        })?;
        listen(&chrome.start_button, "click", |app, _: Event| app.handle_manual_start())?;
        listen(&chrome.picker_refresh_button, "click", |app, _: Event| {
            app.load_volumes()
        })?;
        listen(&chrome.change_button, "click", |app, _: Event| app.show_picker())
    }

    pub(super) fn handle_depth_change(&mut self) -> Result<(), JsValue> {
        let depth = self.chrome.depth_select.value().parse().unwrap_or(wire::DEFAULT_DEPTH);
        self.send_message(ClientMessage::SetDepth { depth })
    }

    pub(super) fn handle_color_mode_change(&mut self) -> Result<(), JsValue> {
        // The `#color-mode` options are 0 (type) and 1 (age).
        let mode = if self.chrome.color_mode_select.value() == "1" {
            wire::ColorMode::Age
        } else {
            wire::ColorMode::Type
        };
        self.send_message(ClientMessage::ColorMode { mode })
    }

    pub(super) fn schedule_filter_send(&mut self) -> Result<(), JsValue> {
        self.cancel_filter_send();
        let id = self.window.set_timeout_with_callback_and_timeout_and_arguments_0(
            self.callbacks.filter_send.as_ref().unchecked_ref(),
            300,
        )?;
        self.session.filter_timer_id = Some(id);
        Ok(())
    }

    /// Make the debounced filter send now, if one is pending.
    fn flush_filter_send(&mut self) -> Result<(), JsValue> {
        if self.session.filter_timer_id.is_some() {
            self.send_filter_now()?;
        }
        Ok(())
    }

    /// Cancel the debounced filter send, if one is pending.
    fn cancel_filter_send(&mut self) {
        if let Some(id) = self.session.filter_timer_id.take() {
            self.window.clear_timeout_with_handle(id);
        }
    }

    pub(super) fn clear_filter(&mut self) -> Result<(), JsValue> {
        self.chrome.filter_ext_input.set_value("");
        self.chrome.filter_name_input.set_value("");
        self.chrome.filter_min_input.set_value("");
        self.send_filter_now()
    }

    /// Send the filter as the toolbar has it, superseding a debounced send still pending.
    pub(super) fn send_filter_now(&mut self) -> Result<(), JsValue> {
        self.cancel_filter_send();
        let chrome = &self.chrome;
        self.send_message(filter_message(
            &chrome.filter_ext_input.value(),
            &chrome.filter_name_input.value(),
            &chrome.filter_min_input.value(),
            &chrome.filter_min_unit_select.value(),
        ))
    }

    /// The breadcrumb of the folder in view: a button for each folder from the root down to it,
    /// which zooms out to that folder, and the canvas's accessible name, which says where it is.
    pub(super) fn build_breadcrumb(&mut self) -> Result<(), JsValue> {
        if self.view.rendered_breadcrumb == self.view.breadcrumb {
            return Ok(());
        }
        let bar = &self.chrome.breadcrumb_bar;
        // Rebuilding removes the crumb a keyboard user just pressed, and the focus with it, which
        // would go back to the top of the page: it goes to the new current crumb instead.
        let had_focus = self
            .document
            .active_element()
            .is_some_and(|element| bar.contains(Some(element.as_ref())));
        bar.set_text_content(None);
        let mut current = None;
        for (index, entry) in self.view.breadcrumb.iter().enumerate() {
            if index > 0 {
                let separator = self.document.create_element("span")?;
                separator.set_class_name("separator");
                separator.set_attribute("aria-hidden", "true")?;
                separator.set_text_content(Some("/"));
                bar.append_child(&separator)?;
            }
            let crumb = self.document.create_element("button")?;
            crumb.set_attribute("type", "button")?;
            crumb.set_text_content(Some(&entry.name));
            if index + 1 == self.view.breadcrumb.len() {
                crumb.set_class_name("current");
                crumb.set_attribute("aria-current", "page")?;
            } else {
                crumb.set_attribute("data-breadcrumb-index", &index.to_string())?;
            }
            bar.append_child(&crumb)?;
            current = Some(crumb);
        }
        if had_focus && let Some(current) = current {
            current.unchecked_into::<HtmlElement>().focus()?;
        }
        self.surface
            .canvas
            .set_attribute("aria-label", &treemap_label(&self.view.breadcrumb, self.view.separator))?;
        self.view.rendered_breadcrumb = self.view.breadcrumb.clone();
        self.scroll_breadcrumb_to_end();
        Ok(())
    }

    /// Show the end of a breadcrumb too long for its bar, the current folder and its nearest parents,
    /// rather than the root's end: the bar clips what doesn't fit.
    pub(super) fn scroll_breadcrumb_to_end(&self) {
        let bar = &self.chrome.breadcrumb_bar;
        bar.set_scroll_left(bar.scroll_width());
    }

    pub(super) fn handle_breadcrumb_event(&mut self, event: Event) -> Result<(), JsValue> {
        match delegated_attribute(&event, "data-breadcrumb-index").and_then(|index| index.parse().ok()) {
            Some(index) => self.handle_breadcrumb_click(index),
            None => Ok(()),
        }
    }

    pub(super) fn handle_breadcrumb_click(&mut self, index: usize) -> Result<(), JsValue> {
        if index + 1 >= self.view.breadcrumb.len() {
            return Ok(());
        }
        self.begin_navigation(ClientMessage::Navigate {
            id: self.view.breadcrumb[index].id,
        })
    }

    /// Zoom out to the parent of the folder in view, as its crumb does; nothing at the root.
    pub(super) fn navigate_up(&mut self) -> Result<(), JsValue> {
        match self.view.breadcrumb.len().checked_sub(2) {
            Some(parent) => self.handle_breadcrumb_click(parent),
            None => Ok(()),
        }
    }

    pub(super) fn show_picker(&mut self) -> Result<(), JsValue> {
        set_hidden(&self.chrome.treemap_view, true)?;
        set_hidden(&self.chrome.picker_element, false)?;
        self.load_volumes()
    }

    pub(super) fn hide_picker(&mut self) -> Result<(), JsValue> {
        set_hidden(&self.chrome.picker_element, true)?;
        set_hidden(&self.chrome.treemap_view, false)?;
        self.resize()
    }

    pub(super) fn load_volumes(&mut self) -> Result<(), JsValue> {
        self.set_picker_message("Loading volumes...")?;
        spawn_local(async move {
            let result = fetch_volumes().await;
            with_app(|app| log_error(app.borrow_mut().apply_volume_result(result)));
        });
        Ok(())
    }

    /// Fill the picker grid with just `message`, announced as the picker's status.
    fn set_picker_message(&self, message: &str) -> Result<(), JsValue> {
        let grid = &self.chrome.picker_grid;
        grid.set_text_content(None);
        self.append_div(grid, "picker-loading", message)?
            .set_attribute("role", "status")
    }

    /// The volume cards, or what went wrong; a failure to fetch them is passed on, for the console.
    pub(super) fn apply_volume_result(&mut self, result: Result<Vec<VolumeInfo>, JsValue>) -> Result<(), JsValue> {
        let message = match result {
            Ok(volumes) if !volumes.is_empty() => {
                self.chrome.picker_grid.set_text_content(None);
                for volume in volumes {
                    self.chrome
                        .picker_grid
                        .append_child(self.create_volume_card(volume)?.as_ref())?;
                }
                return Ok(());
            }
            Ok(_) => "No volumes found",
            Err(error) => {
                self.set_picker_message("Failed to load volumes")?;
                return Err(error);
            }
        };
        self.set_picker_message(message)
    }

    /// A new `<div>` of class `class` holding `text`, at the end of `parent`.
    fn append_div(&self, parent: &Element, class: &str, text: &str) -> Result<Element, JsValue> {
        let div = self.document.create_element("div")?;
        div.set_class_name(class);
        div.set_text_content(Some(text));
        parent.append_child(&div)?;
        Ok(div)
    }

    pub(super) fn create_volume_card(&self, volume: VolumeInfo) -> Result<Element, JsValue> {
        let card = self.document.create_element("div")?;
        card.set_class_name("volume-card");
        self.append_div(&card, "volume-name", &volume.name)?;
        self.append_div(&card, "volume-path", &volume.mount_point)?;
        let bar = self.append_div(&card, "volume-bar", "")?;
        let fill = self.append_div(&bar, "volume-bar-fill", "")?;
        let used_percent = percent(volume.used_bytes, volume.total_bytes);
        // Through the CSSOM: the page's Content-Security-Policy refuses `style` attributes.
        fill.unchecked_ref::<HtmlElement>()
            .style()
            .set_property("width", &format!("{used_percent:.1}%"))?;
        let sizes = format!(
            "{} used of {}",
            format_size(volume.used_bytes),
            format_size(volume.total_bytes)
        );
        self.append_div(&card, "volume-sizes", &sizes)?;
        if !volume.fs_type.is_empty() {
            self.append_div(&card, "volume-fs", &volume.fs_type)?;
        }

        // The delegated picker-grid listeners read this to start the scan; no per-card closure.
        card.set_attribute("data-mount", &volume.mount_point)?;
        // Focusable and announced as a button, which the keydown listener makes it act as.
        card.set_attribute("tabindex", "0")?;
        card.set_attribute("role", "button")?;

        Ok(card)
    }

    pub(super) fn handle_picker_event(&mut self, event: Event) -> Result<(), JsValue> {
        match delegated_attribute(&event, "data-mount") {
            Some(path) => self.scan_path(path),
            None => Ok(()),
        }
    }

    pub(super) fn scan_path(&mut self, path: String) -> Result<(), JsValue> {
        self.hide_picker()?;
        self.send_message(ClientMessage::ScanPath { path })
    }
}
