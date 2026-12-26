use crate::termwindow::InputMap;
use ::window::{
    DeadKeyStatus, KeyCode, KeyEvent, KeyboardLedStatus, Modifiers, RawKeyEvent, WindowOps,
};
use anyhow::Context;
use config::keyassignment::{KeyAssignment, KeyTableEntry};
use mux::pane::{Pane, PerformAssignmentResult};
use mux::tab::TabId;
use mux::Mux;
use smol::Timer;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use termwiz::input::KeyboardEncoding;

#[derive(Debug, Clone)]
pub struct KeyTableStateEntry {
    name: String,
    /// If this activation expires, when it should expire
    expiration: Option<Instant>,
    /// Whether this activation pops itself after recognizing a key press
    one_shot: bool,
    until_unknown: bool,
    prevent_fallback: bool,
    /// The timeout duration; used when updating the expiration
    timeout_milliseconds: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct KeyTableArgs<'a> {
    pub name: &'a str,
    pub timeout_milliseconds: Option<u64>,
    pub replace_current: bool,
    pub one_shot: bool,
    pub until_unknown: bool,
    pub prevent_fallback: bool,
}

#[derive(Debug, Default, Clone)]
pub struct KeyTableState {
    stack: Vec<KeyTableStateEntry>,
}

impl KeyTableState {
    pub fn activate(&mut self, args: KeyTableArgs) {
        if args.replace_current {
            self.pop();
        }
        self.stack.push(KeyTableStateEntry {
            name: args.name.to_string(),
            expiration: args
                .timeout_milliseconds
                .map(|ms| Instant::now() + Duration::from_millis(ms)),
            one_shot: args.one_shot,
            until_unknown: args.until_unknown,
            prevent_fallback: args.prevent_fallback,
            timeout_milliseconds: args.timeout_milliseconds,
        });
    }

    pub fn pop(&mut self) {
        self.stack.pop();
    }

    pub fn clear_stack(&mut self) {
        self.stack.clear();
    }

    pub fn process_expiration(&mut self) -> bool {
        let should_pop = self
            .stack
            .last()
            .map(|entry| match entry.expiration {
                Some(deadline) => Instant::now() >= deadline,
                None => false,
            })
            .unwrap_or(false);
        if !should_pop {
            return false;
        }
        self.pop();
        true
    }

    pub fn pop_until_unknown(&mut self) {
        while self
            .stack
            .last()
            .map(|entry| entry.until_unknown)
            .unwrap_or(false)
        {
            self.pop();
        }
    }

    pub fn current_table(&mut self) -> Option<&str> {
        while self.process_expiration() {}
        self.stack.last().map(|entry| entry.name.as_str())
    }

    fn lookup_key(
        &mut self,
        input_map: &InputMap,
        key: &KeyCode,
        mods: Modifiers,
        only_key_bindings: OnlyKeyBindings,
    ) -> Option<(KeyTableEntry, Option<String>)> {
        while self.process_expiration() {}

        let mut pop_count = 0;
        let mut result = None;

        for stack_entry in self.stack.iter_mut().rev() {
            let name = stack_entry.name.as_str();
            if let Some(entry) = input_map.lookup_key(key, mods, Some(name)) {
                if let Some(timeout) = stack_entry.timeout_milliseconds {
                    stack_entry
                        .expiration
                        .replace(Instant::now() + Duration::from_millis(timeout));
                }
                result = Some((entry, Some(name.to_string())));
                break;
            }

            if stack_entry.until_unknown {
                pop_count += 1;
            }

            if stack_entry.prevent_fallback {
                // If we've passed the key-bindings-only phase, then we want
                // to prevent the default action of passing the key through.
                // Prior to that, we mustn't prevent subsequent phases.
                if only_key_bindings == OnlyKeyBindings::No {
                    result = Some((
                        KeyTableEntry {
                            action: KeyAssignment::Nop,
                        },
                        Some(name.to_string()),
                    ));
                }

                // Whether we explicitly map Nop or not, prevent looking
                // in later key tables on the stack.
                break;
            }
        }

        // This is a little bit tricky: until_unknown needs to
        // pop entries if we didn't match, but since we need to
        // make three separate passes to resolve a key using its
        // various physical, mapped and raw forms, we cannot
        // unilaterally pop here without breaking a later pass.
        // It is only safe to pop here if we did match something:
        // in that case we know that we won't make additional
        // passes.
        // It is important that `pop_until_unknown` is called
        // in the final "no keys matched" case to correctly
        // manage that state transition.
        if result.is_some() {
            for _ in 0..pop_count {
                self.pop();
            }
        }

        result
    }

    pub fn did_process_key(&mut self) {
        let should_pop = self
            .stack
            .last()
            .map(|entry| entry.one_shot)
            .unwrap_or(false);
        if should_pop {
            self.pop();
        }
    }
}

#[derive(Debug)]
pub enum Key {
    Code(::termwiz::input::KeyCode),
    Composed(String),
    None,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum OnlyKeyBindings {
    Yes,
    No,
}

#[derive(Default)]
pub(super) struct InputPassthrough {
    // A tab keeps its mode across pane changes and reordering. Only the
    // effective mode and handled key presses belong to the GUI window.
    enabled_tabs: HashSet<TabId>,
    pub(super) active: bool,
    // Raw codes of the keys whose last press was handled by WezTerm rather
    // than sent to the application. Entries last until the next new press,
    // not until the release, because some releases never arrive (eg: macOS
    // while Command is held) and X11 reports a release before every repeat.
    handled_keys: HashMap<u32, HandledBy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandledBy {
    /// A binding that ran while passthrough was off. It may still switch the
    /// mode later, because Lua callbacks are asynchronous.
    Binding,
    /// The mode changed. The repeats and release must not reach the
    /// application or run any binding.
    ModeSwitch,
}

/// What to do with a binding that matches a key press
#[derive(Debug, PartialEq, Eq)]
enum BindingUse {
    Run,
    /// The application received the original press, so it gets the repeat too
    SendToApplication,
    Consume,
}

/// True if performing `action` directly switches the mode
fn switches_passthrough(action: &KeyAssignment) -> bool {
    match action {
        KeyAssignment::ToggleInputPassthrough => true,
        KeyAssignment::Multiple(actions) => actions.iter().any(switches_passthrough),
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum KeyRoute {
    Bindings,
    Passthrough,
    Toggle,
    Consume,
}

impl InputPassthrough {
    fn toggle(&mut self, tab_id: TabId) {
        if !self.enabled_tabs.remove(&tab_id) {
            self.enabled_tabs.insert(tab_id);
        }
    }

    fn select_tab(&mut self, tab_id: Option<TabId>) -> bool {
        let active = tab_id.is_some_and(|id| self.enabled_tabs.contains(&id));
        let changed = self.active != active;
        self.active = active;
        changed
    }

    pub(super) fn reset_tabs(&mut self) {
        self.enabled_tabs.clear();
    }

    pub(super) fn retain_tabs(&mut self, mut live: impl FnMut(TabId) -> bool) {
        self.enabled_tabs.retain(|&id| live(id));
    }

    /// `raw` is None for text without a physical key, such as an IME commit.
    fn route_key(&mut self, raw: Option<&RawKeyEvent>, is_down: bool, is_toggle: bool) -> KeyRoute {
        let is_new_press = is_down && !raw.is_some_and(|raw| raw.is_repeat);
        if let Some(raw) = raw {
            if is_new_press {
                self.handled_keys.remove(&raw.raw_code);
            } else if let Some(handled_by) = self.handled_keys.get_mut(&raw.raw_code) {
                if self.active {
                    // The application never saw the press
                    *handled_by = HandledBy::ModeSwitch;
                }
                if *handled_by == HandledBy::ModeSwitch {
                    return KeyRoute::Consume;
                }
            }
        }
        if !self.active {
            // Entering the mode is an ordinary assignment, so that LEADER
            // and key tables keep their usual precedence.
            KeyRoute::Bindings
        } else if is_new_press && is_toggle {
            KeyRoute::Toggle
        } else {
            // A repeat can match the toggle after its modifiers are released,
            // but the application already owns that press.
            KeyRoute::Passthrough
        }
    }

    /// Bindings normally repeat, but only a new press may switch the mode.
    /// A repeat can match a different binding from the original press, once
    /// its modifiers are released or LEADER or a key table is done.
    fn binding_use(&self, raw: Option<&RawKeyEvent>, action: &KeyAssignment) -> BindingUse {
        match raw {
            Some(raw) if raw.is_repeat && switches_passthrough(action) => {
                if self.handled_keys.contains_key(&raw.raw_code) {
                    BindingUse::Consume
                } else {
                    BindingUse::SendToApplication
                }
            }
            _ => BindingUse::Run,
        }
    }

    /// Record that WezTerm handled a key press that wasn't sent to the
    /// application.
    fn key_handled(&mut self, raw: Option<&RawKeyEvent>, was_active: bool, is_active: bool) {
        let Some(raw) = raw else { return };
        if was_active != is_active {
            self.handled_keys
                .insert(raw.raw_code, HandledBy::ModeSwitch);
        } else if !is_active && !raw.is_repeat {
            // While active, only the bindings of an overlay such as copy mode
            // can run, and those need to keep repeating.
            self.handled_keys.insert(raw.raw_code, HandledBy::Binding);
        }
    }
}

impl super::TermWindow {
    pub fn input_passthrough_active(&self) -> bool {
        Mux::get()
            .get_active_tab_for_window(self.mux_window_id)
            .is_some_and(|tab| self.input_passthrough.enabled_tabs.contains(&tab.tab_id()))
    }

    pub(super) fn toggle_input_passthrough(&mut self) {
        if let Some(tab) = Mux::get().get_active_tab_for_window(self.mux_window_id) {
            self.input_passthrough.toggle(tab.tab_id());
            self.update_title_post_status();
        }
    }

    // Tab changes can also come from the mux, without an ActivateTab action.
    // Handled keys are kept until their next new press, even if the receiving
    // tab has changed.
    pub(super) fn sync_input_passthrough(&mut self, tab_id: Option<TabId>) {
        if !self.input_passthrough.select_tab(tab_id) {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(window) = &self.window {
            window.set_input_passthrough(self.input_passthrough.active);
        }
        self.leader_is_down = None;
        self.key_table_state.clear_stack();
        self.last_mouse_click = None;
        self.schedule_status_update();
        if let Some(window) = &self.window {
            window.invalidate();
        }
    }

    fn encode_win32_input(&self, pane: &Arc<dyn Pane>, key: &KeyEvent) -> Option<String> {
        if !self.config.allow_win32_input_mode
            || pane.get_keyboard_encoding() != KeyboardEncoding::Win32
        {
            return None;
        }
        key.encode_win32_input_mode()
    }

    fn encode_kitty_input(&self, pane: &Arc<dyn Pane>, key: &KeyEvent) -> Option<String> {
        if !self.config.enable_kitty_keyboard {
            return None;
        }
        if let KeyboardEncoding::Kitty(flags) = pane.get_keyboard_encoding() {
            Some(key.encode_kitty(flags))
        } else {
            None
        }
    }

    fn lookup_key(
        &mut self,
        pane: &Arc<dyn Pane>,
        keycode: &KeyCode,
        mods: Modifiers,
        only_key_bindings: OnlyKeyBindings,
        use_window_bindings: bool,
    ) -> Option<(KeyTableEntry, Option<String>)> {
        if let Some(overlay) = self.pane_state(pane.pane_id()).overlay.as_mut() {
            if let Some((entry, table_name)) = overlay.key_table_state.lookup_key(
                &self.input_map,
                keycode,
                mods,
                only_key_bindings,
            ) {
                return Some((entry, table_name.map(|s| s.to_string())));
            }
        }
        // Local controls on a WezTerm overlay (such as copy mode) still
        // work. The terminal below it never receives those keystrokes.
        if !use_window_bindings {
            return None;
        }
        if let Some((entry, table_name)) =
            self.key_table_state
                .lookup_key(&self.input_map, keycode, mods, only_key_bindings)
        {
            return Some((entry, table_name.map(|s| s.to_string())));
        }
        self.input_map
            .lookup_key(keycode, mods, None)
            .map(|entry| (entry, None))
    }

    fn process_key(
        &mut self,
        pane: &Arc<dyn Pane>,
        context: &dyn WindowOps,
        keycode: &KeyCode,
        raw_modifiers: Modifiers,
        leader_active: bool,
        leader_mod: Modifiers,
        raw: Option<&RawKeyEvent>,
        is_down: bool,
        key_event: Option<&KeyEvent>,
    ) -> bool {
        // Never consume an ordinary raw event here: it still needs IME
        // processing and the normal terminal keyboard encoding.
        let use_bindings = match self.input_passthrough.route_key(
            raw,
            is_down,
            self.input_map.is_passthrough_toggle(keycode, raw_modifiers),
        ) {
            KeyRoute::Toggle => {
                self.toggle_input_passthrough();
                self.input_passthrough.key_handled(raw, true, false);
                return true;
            }
            KeyRoute::Consume => return true,
            KeyRoute::Bindings => true,
            KeyRoute::Passthrough => false,
        };

        if is_down
            && self.process_binding(
                pane,
                context,
                keycode,
                raw_modifiers,
                leader_active,
                leader_mod,
                raw,
                key_event,
                use_bindings,
            )
        {
            // The mode can also change through LEADER, a key table, Multiple,
            // the command palette or by activating another tab. Compare the
            // result rather than the action to cover them all.
            let is_active = self.input_passthrough_active();
            self.input_passthrough
                .key_handled(raw, !use_bindings, is_active);
            return true;
        }

        self.send_bypassing_compose(
            pane,
            context,
            keycode,
            raw_modifiers,
            leader_active,
            is_down,
            key_event,
        )
    }

    /// Returns true if the key press was handled by WezTerm itself
    fn process_binding(
        &mut self,
        pane: &Arc<dyn Pane>,
        context: &dyn WindowOps,
        keycode: &KeyCode,
        raw_modifiers: Modifiers,
        leader_active: bool,
        leader_mod: Modifiers,
        raw: Option<&RawKeyEvent>,
        key_event: Option<&KeyEvent>,
        use_bindings: bool,
    ) -> bool {
        let only_key_bindings = if key_event.is_some() {
            OnlyKeyBindings::No
        } else {
            OnlyKeyBindings::Yes
        };
        if !leader_active && use_bindings {
            // Check to see if this key-press is the leader activating
            if let Some(duration) = self.input_map.is_leader(&keycode, raw_modifiers) {
                // Yes; record its expiration
                let target = std::time::Instant::now() + duration;
                self.leader_is_down.replace(target);
                self.update_title();
                // schedule an invalidation so that the cursor or status
                // area will be repainted at the right time
                if let Some(window) = self.window.clone() {
                    promise::spawn::spawn(async move {
                        Timer::at(target).await;
                        window.invalidate();
                    })
                    .detach();
                }
                return true;
            }
        }

        if only_key_bindings == OnlyKeyBindings::No {
            if let Some(modal) = self.get_modal() {
                if let Key::Code(term_key) = self.win_key_code_to_termwiz_key_code(keycode) {
                    match modal.key_down(term_key, raw_modifiers.remove_positional_mods(), self) {
                        Ok(true) => return true,
                        Ok(false) => {}
                        Err(err) => {
                            log::error!("Error dispatching key to modal: {err:#}");
                            return true;
                        }
                    }
                }
            }
        }

        if let Some((entry, table_name)) = self.lookup_key(
            pane,
            &keycode,
            raw_modifiers | leader_mod,
            only_key_bindings,
            use_bindings,
        ) {
            match self.input_passthrough.binding_use(raw, &entry.action) {
                BindingUse::Run => {}
                BindingUse::SendToApplication => return false,
                BindingUse::Consume => return true,
            }
            if self.config.debug_key_events {
                log::info!(
                    "{}{:?} {:?} -> perform {:?}",
                    match table_name {
                        Some(name) => format!("table:{} ", name),
                        None => String::new(),
                    },
                    keycode,
                    raw_modifiers | leader_mod,
                    entry.action,
                );
            }

            self.key_table_state.did_process_key();
            let handled = match self.perform_key_assignment(&pane, &entry.action) {
                Ok(PerformAssignmentResult::Handled) => true,
                Err(_) => true,
                Ok(_) => false,
            };

            if handled {
                context.invalidate();

                if leader_active {
                    // A successful leader key-lookup cancels the leader
                    // virtual modifier state
                    self.leader_done();
                }

                return true;
            }
        }

        false
    }

    /// Send a key directly to the pane if its ALT modifier is configured to
    /// bypass composition. Returns true if the key was sent.
    fn send_bypassing_compose(
        &mut self,
        pane: &Arc<dyn Pane>,
        context: &dyn WindowOps,
        keycode: &KeyCode,
        raw_modifiers: Modifiers,
        leader_active: bool,
        is_down: bool,
        key_event: Option<&KeyEvent>,
    ) -> bool {
        // While the leader modifier is active, only registered
        // keybindings are recognized.
        let only_key_bindings = if key_event.is_none() || leader_active {
            OnlyKeyBindings::Yes
        } else {
            OnlyKeyBindings::No
        };

        if only_key_bindings == OnlyKeyBindings::No {
            let config = &self.config;

            // This is a bit ugly.
            // Not all of our platforms report LEFT|RIGHT ALT; most report just ALT.
            // For those that do distinguish between them we want to respect the left vs.
            // right settings for the compose behavior.
            // Otherwise, if the event didn't include left vs. right then we want to
            // respect the generic compose behavior.
            let bypass_compose =
                    // Left ALT and they disabled compose
                    (raw_modifiers.contains(Modifiers::LEFT_ALT)
                    && !config.send_composed_key_when_left_alt_is_pressed)
                    // Right ALT and they disabled compose
                    || (raw_modifiers.contains(Modifiers::RIGHT_ALT)
                        && !config.send_composed_key_when_right_alt_is_pressed)
                    // Generic ALT and they disabled generic compose
                    || (!raw_modifiers.contains(Modifiers::RIGHT_ALT)
                        && !raw_modifiers.contains(Modifiers::LEFT_ALT)
                        && raw_modifiers.contains(Modifiers::ALT)
                        && !(config.send_composed_key_when_left_alt_is_pressed
                             || config.send_composed_key_when_right_alt_is_pressed));

            if bypass_compose {
                if let Key::Code(term_key) = self.win_key_code_to_termwiz_key_code(keycode) {
                    let tw_raw_modifiers = raw_modifiers;

                    let mut did_encode = false;
                    if let Some(key_event) = key_event {
                        if let Some(encoded) = self.encode_win32_input(&pane, &key_event) {
                            if self.config.debug_key_events {
                                log::info!("win32: Encoded input as {:?}", encoded);
                            }
                            pane.writer()
                                .write_all(encoded.as_bytes())
                                .context("sending win32-input-mode encoded data")
                                .ok();
                            did_encode = true;
                        } else if let Some(encoded) = self.encode_kitty_input(&pane, &key_event) {
                            if self.config.debug_key_events {
                                log::info!("kitty: Encoded input as {:?}", encoded);
                            }
                            pane.writer()
                                .write_all(encoded.as_bytes())
                                .context("sending kitty encoded data")
                                .ok();
                            did_encode = true;
                        }
                    };
                    if !did_encode {
                        if self.config.debug_key_events {
                            log::info!(
                                "{:?} {:?} -> send to pane {:?} {:?}",
                                keycode,
                                raw_modifiers,
                                term_key,
                                tw_raw_modifiers
                            );
                        }

                        did_encode = if is_down {
                            pane.key_down(term_key, tw_raw_modifiers)
                        } else {
                            pane.key_up(term_key, tw_raw_modifiers)
                        }
                        .is_ok();
                    };

                    if did_encode {
                        if is_down
                            && !keycode.is_modifier()
                            && self.pane_state(pane.pane_id()).overlay.is_none()
                        {
                            self.maybe_scroll_to_bottom_for_input(&pane);
                        }
                        if is_down
                            && self.config.hide_mouse_cursor_when_typing
                            && !keycode.is_modifier()
                        {
                            context.set_cursor(None);
                        }
                        if !keycode.is_modifier() {
                            context.invalidate();
                        }

                        return true;
                    }
                }
            }
        }

        false
    }

    pub fn raw_key_event_impl(&mut self, key: RawKeyEvent, context: &dyn WindowOps) {
        let pane = match self.input_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        // The leader key is a kind of modal modifier key.
        // It is allowed to be active for up to the leader timeout duration,
        // after which it auto-deactivates.
        let (leader_active, leader_mod) = if self.leader_is_active_mut() {
            // Currently active
            (true, Modifiers::LEADER)
        } else {
            (false, Modifiers::NONE)
        };

        if self.config.debug_key_events {
            log::info!(
                "key_event {:?} {}",
                key,
                if leader_active { "LEADER" } else { "" }
            );
        } else {
            log::trace!(
                "key_event {:?} {}",
                key,
                if leader_active { "LEADER" } else { "" }
            );
        }

        let modifier_and_leds = (key.modifiers, key.leds);
        if self.current_modifier_and_leds != modifier_and_leds {
            self.current_modifier_and_leds = modifier_and_leds;
            self.schedule_next_status_update();
        }

        // First, try to match raw physical key
        let phys_key = match &key.key {
            phys @ KeyCode::Physical(_) => Some(phys.clone()),
            _ => key.phys_code.map(KeyCode::Physical),
        };

        if let Some(phys_key) = &phys_key {
            if self.process_key(
                &pane,
                context,
                &phys_key,
                key.modifiers,
                leader_active,
                leader_mod,
                Some(&key),
                key.key_is_down,
                None,
            ) {
                key.set_handled();
                return;
            }
        }

        // Then try the raw code
        let raw_key = match &key.key {
            raw @ KeyCode::RawCode(_) => raw.clone(),
            _ => KeyCode::RawCode(key.raw_code),
        };
        if self.process_key(
            &pane,
            context,
            &raw_key,
            key.modifiers,
            leader_active,
            leader_mod,
            Some(&key),
            key.key_is_down,
            None,
        ) {
            key.set_handled();
            return;
        }

        if phys_key.as_ref() == Some(&key.key) || raw_key == key.key {
            // We already matched against whatever key.key is, so no need
            // to do it again below
            return;
        }

        if self.process_key(
            &pane,
            context,
            &key.key,
            key.modifiers,
            leader_active,
            leader_mod,
            Some(&key),
            key.key_is_down,
            None,
        ) {
            key.set_handled();
        }
    }

    pub fn current_modifier_and_led_state(&self) -> (Modifiers, KeyboardLedStatus) {
        self.current_modifier_and_leds
    }

    pub fn leader_is_active(&self) -> bool {
        match self.leader_is_down.as_ref() {
            Some(expiry) if *expiry > std::time::Instant::now() => {
                self.update_next_frame_time(Some(*expiry));
                true
            }
            Some(_) => false,
            None => false,
        }
    }

    pub fn leader_is_active_mut(&mut self) -> bool {
        match self.leader_is_down.as_ref() {
            Some(expiry) if *expiry > std::time::Instant::now() => {
                self.update_next_frame_time(Some(*expiry));
                true
            }
            Some(_) => {
                self.leader_done();
                false
            }
            None => false,
        }
    }

    pub fn current_key_table_name(&mut self) -> Option<String> {
        let mut name = None;

        if let Some(pane) = self.get_active_pane_or_overlay() {
            if let Some(overlay) = self.pane_state(pane.pane_id()).overlay.as_mut() {
                name = overlay
                    .key_table_state
                    .current_table()
                    .map(|s| s.to_string());

                if let Some(entry) = overlay.key_table_state.stack.last() {
                    if let Some(expiry) = entry.expiration {
                        self.update_next_frame_time(Some(expiry));
                    }
                }
            }
        }
        if name.is_none() {
            name = self.key_table_state.current_table().map(|s| s.to_string());
        }
        if let Some(entry) = self.key_table_state.stack.last() {
            if let Some(expiry) = entry.expiration {
                self.update_next_frame_time(Some(expiry));
            }
        }
        name
    }

    pub fn composition_status(&self) -> &DeadKeyStatus {
        &self.dead_key_status
    }

    fn leader_done(&mut self) {
        self.leader_is_down.take();
        self.update_title();
        if let Some(window) = &self.window {
            window.invalidate();
        }
    }

    pub fn key_event_impl(&mut self, window_key: KeyEvent, context: &dyn WindowOps) {
        let pane = match self.input_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        // The leader key is a kind of modal modifier key.
        // It is allowed to be active for up to the leader timeout duration,
        // after which it auto-deactivates.
        let (leader_active, leader_mod) = if self.leader_is_active_mut() {
            // Currently active
            (true, Modifiers::LEADER)
        } else {
            (false, Modifiers::NONE)
        };

        if self.config.debug_key_events {
            log::info!(
                "key_event {:?} {}",
                window_key,
                if leader_active { "LEADER" } else { "" }
            );
        } else {
            log::trace!(
                "key_event {:?} {}",
                window_key,
                if leader_active { "LEADER" } else { "" }
            );
        }

        let modifiers = window_key.modifiers;

        if self.process_key(
            &pane,
            context,
            &window_key.key,
            window_key.modifiers,
            leader_active,
            leader_mod,
            window_key.raw.as_ref(),
            window_key.key_is_down,
            Some(&window_key),
        ) {
            return;
        }

        // If we get here, then none of the keys matched
        // any key table rules. Therefore, we should pop all `until_unknown`
        // entries from the stack.
        if window_key.key_is_down {
            self.key_table_state.pop_until_unknown();
        }

        let key = self.win_key_code_to_termwiz_key_code(&window_key.key);

        match key {
            Key::Code(key) => {
                if window_key.key_is_down && !key.is_modifier() {
                    if leader_active {
                        // Leader was pressed and this non-modifier keypress isn't
                        // a registered key binding; swallow this event and cancel
                        // the leader modifier.
                        self.leader_done();
                        return;
                    }
                    self.key_table_state.did_process_key();
                }

                if let Some(modal) = self.get_modal() {
                    if window_key.key_is_down {
                        modal.key_down(key, modifiers, self).ok();
                    }
                    return;
                }

                let res = if let Some(encoded) = self.encode_win32_input(&pane, &window_key) {
                    if self.config.debug_key_events {
                        log::info!("win32: Encoded input as {:?}", encoded);
                    }
                    pane.writer()
                        .write_all(encoded.as_bytes())
                        .context("sending win32-input-mode encoded data")
                } else if let Some(encoded) = self.encode_kitty_input(&pane, &window_key) {
                    if self.config.debug_key_events {
                        log::info!("kitty: Encoded input as {:?}", encoded);
                    }
                    pane.writer()
                        .write_all(encoded.as_bytes())
                        .context("sending kitty encoded data")
                } else {
                    if self.config.debug_key_events {
                        log::info!(
                            "send to pane {} key={:?} mods={:?}",
                            if window_key.key_is_down { "DOWN" } else { "UP" },
                            key,
                            modifiers
                        );
                    }

                    if window_key.key_is_down {
                        pane.key_down(key, modifiers)
                    } else {
                        pane.key_up(key, modifiers)
                    }
                };

                if res.is_ok() {
                    if window_key.key_is_down
                        && !key.is_modifier()
                        && self.pane_state(pane.pane_id()).overlay.is_none()
                    {
                        self.maybe_scroll_to_bottom_for_input(&pane);
                    }
                    if window_key.key_is_down
                        && self.config.hide_mouse_cursor_when_typing
                        && !key.is_modifier()
                    {
                        context.set_cursor(None);
                    }
                    if !key.is_modifier() {
                        context.invalidate();
                    }
                }
            }
            Key::Composed(s) => {
                if !window_key.key_is_down {
                    return;
                }
                if leader_active {
                    // Leader was pressed and this non-modifier keypress isn't
                    // a registered key binding; swallow this event and cancel
                    // the leader modifier.
                    self.leader_done();
                    return;
                }
                self.key_table_state.did_process_key();
                if self.config.debug_key_events {
                    log::info!("send to pane string={:?}", s);
                }
                if let Err(err) = pane.send_composed_text(&s) {
                    log::error!("failed to send composed text to pane: {err:#}");
                }
                self.maybe_scroll_to_bottom_for_input(&pane);
                context.invalidate();
            }
            Key::None => {}
        }
    }

    pub fn win_key_code_to_termwiz_key_code(&self, key: &::window::KeyCode) -> Key {
        use ::termwiz::input::KeyCode as KC;
        use ::window::KeyCode as WK;

        let code = match key {
            // TODO: consider eliminating these codes from termwiz::input::KeyCode
            WK::Char('\r') => KC::Enter,
            WK::Char('\t') => KC::Tab,
            WK::Char('\u{08}') => {
                if self.config.swap_backspace_and_delete {
                    KC::Delete
                } else {
                    KC::Backspace
                }
            }
            WK::Char('\u{7f}') => {
                if self.config.swap_backspace_and_delete {
                    KC::Backspace
                } else {
                    KC::Delete
                }
            }
            WK::Char('\u{1b}') => KC::Escape,
            WK::RawCode(_) => return Key::None,
            WK::Physical(phys) => {
                return self.win_key_code_to_termwiz_key_code(&phys.to_key_code())
            }

            WK::Char(c) => KC::Char(*c),
            WK::Composed(ref s) => {
                let mut chars = s.chars();
                if let Some(first_char) = chars.next() {
                    if chars.next().is_none() {
                        // Was just a single char after all
                        return self.win_key_code_to_termwiz_key_code(&WK::Char(first_char));
                    }
                }
                return Key::Composed(s.to_owned());
            }
            WK::Function(f) => KC::Function(*f),
            WK::LeftArrow => KC::LeftArrow,
            WK::RightArrow => KC::RightArrow,
            WK::UpArrow => KC::UpArrow,
            WK::DownArrow => KC::DownArrow,
            WK::Home => KC::Home,
            WK::End => KC::End,
            WK::PageUp => KC::PageUp,
            WK::PageDown => KC::PageDown,
            WK::Insert => KC::Insert,
            WK::Hyper => KC::Hyper,
            WK::Super => KC::Super,
            WK::Meta => KC::Meta,
            WK::Cancel => KC::Cancel,
            WK::Clear => KC::Clear,
            WK::Shift => KC::Shift,
            WK::LeftShift => KC::LeftShift,
            WK::RightShift => KC::RightShift,
            WK::Control => KC::Control,
            WK::LeftControl => KC::LeftControl,
            WK::RightControl => KC::RightControl,
            WK::Alt => KC::Alt,
            WK::LeftAlt => KC::LeftAlt,
            WK::RightAlt => KC::RightAlt,
            WK::Pause => KC::Pause,
            WK::CapsLock => KC::CapsLock,
            WK::VoidSymbol => return Key::None,
            WK::Select => KC::Select,
            WK::Print => KC::Print,
            WK::Execute => KC::Execute,
            WK::PrintScreen => KC::PrintScreen,
            WK::Help => KC::Help,
            WK::LeftWindows => KC::LeftWindows,
            WK::RightWindows => KC::RightWindows,
            WK::Sleep => KC::Sleep,
            WK::Multiply => KC::Multiply,
            WK::Applications => KC::Applications,
            WK::Add => KC::Add,
            WK::Numpad(0) => KC::Numpad0,
            WK::Numpad(1) => KC::Numpad1,
            WK::Numpad(2) => KC::Numpad2,
            WK::Numpad(3) => KC::Numpad3,
            WK::Numpad(4) => KC::Numpad4,
            WK::Numpad(5) => KC::Numpad5,
            WK::Numpad(6) => KC::Numpad6,
            WK::Numpad(7) => KC::Numpad7,
            WK::Numpad(8) => KC::Numpad8,
            WK::Numpad(9) => KC::Numpad9,
            WK::Numpad(_) => return Key::None,
            WK::Separator => KC::Separator,
            WK::Subtract => KC::Subtract,
            WK::Decimal => KC::Decimal,
            WK::Divide => KC::Divide,
            WK::NumLock => KC::NumLock,
            WK::ScrollLock => KC::ScrollLock,
            WK::Copy => KC::Copy,
            WK::Cut => KC::Cut,
            WK::Paste => KC::Paste,
            WK::BrowserBack => KC::BrowserBack,
            WK::BrowserForward => KC::BrowserForward,
            WK::BrowserRefresh => KC::BrowserRefresh,
            WK::BrowserStop => KC::BrowserStop,
            WK::BrowserSearch => KC::BrowserSearch,
            WK::BrowserFavorites => KC::BrowserFavorites,
            WK::BrowserHome => KC::BrowserHome,
            WK::VolumeMute => KC::VolumeMute,
            WK::VolumeDown => KC::VolumeDown,
            WK::VolumeUp => KC::VolumeUp,
            WK::MediaNextTrack => KC::MediaNextTrack,
            WK::MediaPrevTrack => KC::MediaPrevTrack,
            WK::MediaStop => KC::MediaStop,
            WK::MediaPlayPause => KC::MediaPlayPause,
            WK::ApplicationLeftArrow => KC::ApplicationLeftArrow,
            WK::ApplicationRightArrow => KC::ApplicationRightArrow,
            WK::ApplicationUpArrow => KC::ApplicationUpArrow,
            WK::ApplicationDownArrow => KC::ApplicationDownArrow,
            WK::KeyPadHome => KC::KeyPadHome,
            WK::KeyPadEnd => KC::KeyPadEnd,
            WK::KeyPadBegin => KC::KeyPadBegin,
            WK::KeyPadPageUp => KC::KeyPadPageUp,
            WK::KeyPadPageDown => KC::KeyPadPageDown,
        };
        Key::Code(code)
    }
}

#[cfg(test)]
mod passthrough_tests {
    use super::*;
    use window::Handled;

    const F11: u32 = 95;

    fn raw_event(raw_code: u32, key_is_down: bool, is_repeat: bool) -> RawKeyEvent {
        RawKeyEvent {
            key: KeyCode::RawCode(raw_code),
            modifiers: Modifiers::NONE,
            leds: KeyboardLedStatus::empty(),
            phys_code: None,
            raw_code,
            #[cfg(windows)]
            scan_code: 0,
            repeat_count: 1,
            is_repeat,
            key_is_down,
            handled: Handled::new(),
        }
    }

    fn press(state: &mut InputPassthrough, code: u32, is_toggle: bool) -> KeyRoute {
        state.route_key(Some(&raw_event(code, true, false)), true, is_toggle)
    }

    fn repeat(state: &mut InputPassthrough, code: u32, is_toggle: bool) -> KeyRoute {
        state.route_key(Some(&raw_event(code, true, true)), true, is_toggle)
    }

    fn release(state: &mut InputPassthrough, code: u32, is_toggle: bool) -> KeyRoute {
        state.route_key(Some(&raw_event(code, false, false)), false, is_toggle)
    }

    /// Switch the mode the way that `process_key` does for a key press
    fn switch(state: &mut InputPassthrough, code: u32) {
        let was_active = state.active;
        state.toggle(1);
        assert!(state.select_tab(Some(1)));
        state.key_handled(Some(&raw_event(code, true, false)), was_active, !was_active);
    }

    fn active_state() -> InputPassthrough {
        let mut state = InputPassthrough::default();
        state.toggle(1);
        assert!(state.select_tab(Some(1)));
        state
    }

    #[test]
    fn toggle_uses_the_normal_bindings_until_the_mode_is_active() {
        let mut state = InputPassthrough::default();
        // LEADER and key tables are resolved by the Bindings route
        assert_eq!(press(&mut state, F11, true), KeyRoute::Bindings);
        switch(&mut state, F11);
        assert_eq!(release(&mut state, F11, true), KeyRoute::Consume);
        assert_eq!(press(&mut state, F11, true), KeyRoute::Toggle);
    }

    #[test]
    fn repeats_and_release_of_the_switching_key_are_consumed() {
        let mut state = InputPassthrough::default();
        // Whether the key itself is a toggle doesn't matter: it can have
        // switched the mode through LEADER, a key table or Multiple.
        for is_toggle in [true, false] {
            // Once to enter the mode, and once to leave it
            for _ in 0..2 {
                press(&mut state, F11, is_toggle);
                switch(&mut state, F11);
                assert_eq!(repeat(&mut state, F11, is_toggle), KeyRoute::Consume);
                // X11 releases the key before each repeat
                assert_eq!(release(&mut state, F11, is_toggle), KeyRoute::Consume);
                assert_eq!(repeat(&mut state, F11, is_toggle), KeyRoute::Consume);
                assert_eq!(release(&mut state, F11, is_toggle), KeyRoute::Consume);
            }
        }
        assert!(!state.active);
    }

    #[test]
    fn a_new_press_works_when_the_release_was_lost() {
        let mut state = InputPassthrough::default();
        press(&mut state, F11, true);
        switch(&mut state, F11);
        assert_eq!(press(&mut state, F11, true), KeyRoute::Toggle);
        switch(&mut state, F11);
        assert_eq!(press(&mut state, F11, true), KeyRoute::Bindings);
        assert_eq!(release(&mut state, F11, true), KeyRoute::Bindings);
    }

    #[test]
    fn text_without_a_physical_key_toggles_every_time() {
        let mut state = InputPassthrough::default();
        assert_eq!(state.route_key(None, true, true), KeyRoute::Bindings);
        state.toggle(1);
        state.select_tab(Some(1));
        state.key_handled(None, !state.active, state.active);
        assert_eq!(state.route_key(None, true, true), KeyRoute::Toggle);
        state.toggle(1);
        state.select_tab(Some(1));
        state.key_handled(None, !state.active, state.active);
        assert_eq!(state.route_key(None, true, false), KeyRoute::Bindings);
    }

    #[test]
    fn releasing_modifiers_first_does_not_toggle() {
        let mut state = active_state();
        // Ctrl+F11 belongs to the application. Its repeats look like the
        // F11 toggle once Ctrl is released.
        assert_eq!(press(&mut state, F11, false), KeyRoute::Passthrough);
        assert_eq!(repeat(&mut state, F11, true), KeyRoute::Passthrough);
        assert_eq!(release(&mut state, F11, true), KeyRoute::Passthrough);
        assert_eq!(press(&mut state, F11, true), KeyRoute::Toggle);
    }

    #[test]
    fn consumed_key_does_not_affect_other_keys_or_follow_the_tab() {
        let mut state = InputPassthrough::default();
        press(&mut state, F11, true);
        switch(&mut state, F11);
        assert_eq!(press(&mut state, 45, false), KeyRoute::Passthrough);
        assert_eq!(repeat(&mut state, 45, false), KeyRoute::Passthrough);
        assert!(state.select_tab(Some(2)));
        assert_eq!(repeat(&mut state, F11, true), KeyRoute::Consume);
        assert_eq!(release(&mut state, F11, true), KeyRoute::Consume);
        assert_eq!(press(&mut state, 45, false), KeyRoute::Bindings);
        assert_eq!(press(&mut state, F11, true), KeyRoute::Bindings);
    }

    #[test]
    fn mode_follows_tab_id() {
        let mut state = InputPassthrough::default();
        state.toggle(10);
        assert!(state.select_tab(Some(10)));
        // Changing the active pane within this tab doesn't change the mode.
        assert!(!state.select_tab(Some(10)));
        assert!(state.select_tab(Some(20)));
        assert!(!state.active);
        state.toggle(20);
        assert!(state.select_tab(Some(20)));
        assert!(!state.select_tab(Some(10)));
        assert!(state.active);
    }

    #[test]
    fn closing_a_tab_and_reloading_clear_the_right_modes() {
        let mut state = InputPassthrough::default();
        state.toggle(1);
        state.toggle(2);
        state.select_tab(Some(1));
        state.retain_tabs(|id| id != 1);
        assert!(state.select_tab(None));
        assert!(!state.active);
        assert!(!state.select_tab(Some(3)));
        assert!(state.select_tab(Some(2)));
        state.toggle(3);
        state.reset_tabs();
        assert!(state.select_tab(Some(2)));
        assert!(!state.select_tab(Some(3)));
        assert!(!state.active);
    }

    /// Drives the real key lookup, routing and key tracking. Only the parts
    /// that need a window and a pane are replaced: performing the action and
    /// sending the key to the application.
    struct Keyboard {
        input_map: InputMap,
        tables: KeyTableState,
        state: InputPassthrough,
        leader: bool,
        /// What the application received
        sent: Vec<&'static str>,
        /// Lua callbacks that haven't run yet
        callbacks: usize,
    }

    impl Keyboard {
        fn new(bindings: Vec<(KeyCode, Modifiers, KeyAssignment)>) -> Self {
            Self {
                input_map: InputMap::with_bindings(bindings),
                tables: KeyTableState::default(),
                state: InputPassthrough::default(),
                leader: false,
                sent: vec![],
                callbacks: 0,
            }
        }

        fn perform(&mut self, action: &KeyAssignment) {
            match action {
                KeyAssignment::ToggleInputPassthrough => {
                    self.state.toggle(1);
                    self.state.select_tab(Some(1));
                    self.tables.clear_stack();
                }
                KeyAssignment::Multiple(actions) => actions.iter().for_each(|a| self.perform(a)),
                KeyAssignment::EmitEvent(_) => self.callbacks += 1,
                _ => {}
            }
        }

        fn run_callbacks(&mut self) {
            for _ in 0..std::mem::take(&mut self.callbacks) {
                self.perform(&KeyAssignment::ToggleInputPassthrough);
            }
        }

        fn down(&mut self, n: u8, mods: Modifiers, is_repeat: bool) {
            let key = KeyCode::Function(n);
            let raw = raw_event(n.into(), true, is_repeat);
            let is_toggle = self.input_map.is_passthrough_toggle(&key, mods);
            let was_active = self.state.active;
            match self.state.route_key(Some(&raw), true, is_toggle) {
                KeyRoute::Consume => return,
                KeyRoute::Toggle => {
                    self.perform(&KeyAssignment::ToggleInputPassthrough);
                    self.state.key_handled(Some(&raw), true, false);
                    return;
                }
                KeyRoute::Passthrough => {}
                KeyRoute::Bindings => {
                    let mods = if std::mem::take(&mut self.leader) {
                        mods | Modifiers::LEADER
                    } else {
                        mods
                    };
                    let entry = self
                        .tables
                        .lookup_key(&self.input_map, &key, mods, OnlyKeyBindings::No)
                        .map(|(entry, _)| entry)
                        .or_else(|| self.input_map.lookup_key(&key, mods, None));
                    if let Some(entry) = entry {
                        match self.state.binding_use(Some(&raw), &entry.action) {
                            BindingUse::Run => {
                                self.tables.did_process_key();
                                self.perform(&entry.action);
                                self.state
                                    .key_handled(Some(&raw), was_active, self.state.active);
                                return;
                            }
                            BindingUse::Consume => return,
                            BindingUse::SendToApplication => {}
                        }
                    }
                }
            }
            self.sent.push(if is_repeat { "repeat" } else { "press" });
        }

        fn up(&mut self, n: u8) {
            let raw = raw_event(n.into(), false, false);
            if self.state.route_key(Some(&raw), false, false) != KeyRoute::Consume {
                self.sent.push("release");
            }
        }
    }

    fn toggle_on_f11() -> (KeyCode, Modifiers, KeyAssignment) {
        (
            KeyCode::Function(11),
            Modifiers::NONE,
            KeyAssignment::ToggleInputPassthrough,
        )
    }

    #[test]
    fn releasing_modifiers_first_does_not_enter_the_mode() {
        let mut kb = Keyboard::new(vec![toggle_on_f11()]);
        kb.down(11, Modifiers::CTRL, false);
        kb.down(11, Modifiers::NONE, true);
        kb.up(11);
        assert!(!kb.state.active);
        assert_eq!(kb.sent, ["press", "repeat", "release"]);
        kb.down(11, Modifiers::NONE, false);
        assert!(kb.state.active);
    }

    #[test]
    fn repeat_after_leader_or_one_shot_table_does_not_enter_the_mode() {
        let f11 = KeyCode::Function(11);
        let mut kb = Keyboard::new(vec![
            toggle_on_f11(),
            (f11.clone(), Modifiers::LEADER, KeyAssignment::SpawnWindow),
        ]);
        kb.leader = true;
        kb.down(11, Modifiers::NONE, false);
        kb.down(11, Modifiers::NONE, true);
        assert!(!kb.state.active);
        assert!(kb.sent.is_empty());

        kb.input_map
            .keys
            .by_name
            .entry("t".into())
            .or_default()
            .insert(
                (f11, Modifiers::NONE),
                KeyTableEntry {
                    action: KeyAssignment::SpawnWindow,
                },
            );
        kb.tables.activate(KeyTableArgs {
            name: "t",
            timeout_milliseconds: None,
            replace_current: false,
            one_shot: true,
            until_unknown: false,
            prevent_fallback: false,
        });
        kb.down(11, Modifiers::NONE, false);
        assert!(kb.tables.current_table().is_none());
        kb.down(11, Modifiers::NONE, true);
        assert!(!kb.state.active);
        assert!(kb.sent.is_empty());
    }

    #[test]
    fn indirect_switches_do_not_leak_the_key() {
        for action in [
            KeyAssignment::Multiple(vec![
                KeyAssignment::Nop,
                KeyAssignment::ToggleInputPassthrough,
            ]),
            // How wezterm.action_callback is represented
            KeyAssignment::EmitEvent("user-defined-0".into()),
        ] {
            let mut kb = Keyboard::new(vec![
                toggle_on_f11(),
                (KeyCode::Function(9), Modifiers::NONE, action),
            ]);
            kb.down(9, Modifiers::NONE, false);
            kb.run_callbacks();
            assert!(kb.state.active);
            kb.down(9, Modifiers::NONE, true);
            kb.down(9, Modifiers::NONE, true);
            kb.up(9);
            kb.run_callbacks();
            assert!(kb.state.active);
            assert!(kb.sent.is_empty());
            // The next press belongs to the application
            kb.down(9, Modifiers::NONE, false);
            kb.up(9);
            assert_eq!(kb.sent, ["press", "release"]);
        }
    }

    #[test]
    fn other_bindings_keep_repeating() {
        let mut kb = Keyboard::new(vec![
            toggle_on_f11(),
            (
                KeyCode::Function(9),
                Modifiers::NONE,
                KeyAssignment::EmitEvent("other".into()),
            ),
        ]);
        kb.down(9, Modifiers::NONE, false);
        kb.down(9, Modifiers::NONE, true);
        kb.down(9, Modifiers::NONE, true);
        assert_eq!(kb.callbacks, 3);
    }

    #[test]
    fn overlay_bindings_are_not_tracked_during_passthrough() {
        let mut state = active_state();
        assert_eq!(press(&mut state, 45, false), KeyRoute::Passthrough);
        // eg: `j` in copy mode
        state.key_handled(Some(&raw_event(45, true, false)), true, true);
        assert_eq!(repeat(&mut state, 45, false), KeyRoute::Passthrough);
    }
}
