# `ToggleInputPassthrough`

Toggles input passthrough for the current GUI window. Press the key once to
send input to the application in the pane and again to restore WezTerm's
bindings. There is no default shortcut.

```lua
local wezterm = require 'wezterm'
local config = wezterm.config_builder()

config.keys = {
  { key = 'F11', mods = 'NONE', action = wezterm.action.ToggleInputPassthrough },
}

return config
```

Choose a key that reaches WezTerm and that you do not need in the application.
If you already have a `config.keys` list, add the entry to that list. Every
direct binding of this action in `config.keys` without `LEADER` can switch the
mode off. At least one such binding is required to enter the mode. A binding in
a named key table or an action inside `Multiple` cannot serve as the exit key.

* The window title starts with `[PASSTHROUGH]` while the mode is active. It
  applies across tabs and panes in that window. Changing focus preserves the
  mode. Reloading the configuration turns it off.
* Switching modes cancels a pending leader and clears the window's active key
  tables. During passthrough, the toggle keys are reserved. Other keys use the
  normal terminal encoding, including the keyboard protocol the application
  has requested. OS shortcuts may be intercepted before reaching WezTerm.
* Mouse bindings in the terminal area are skipped, including Shift overrides.
  Applications must request [mouse reporting](../../mouse.md) to receive clicks
  and drags. The usual alternate-screen wheel emulation still applies. The tab
  bar, split handles and window controls remain available.

See [window:input_passthrough_active()](../window/input_passthrough_active.md)
for a status bar example.
