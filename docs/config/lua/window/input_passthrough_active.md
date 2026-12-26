# `window:input_passthrough_active()`

Returns `true` when [ToggleInputPassthrough](../keyassignment/ToggleInputPassthrough.md)
has enabled input passthrough for the active tab in this window. Switching tabs
changes which tab is queried. All panes in the same tab share its setting.

To show the mode in the tab bar, add this handler before returning your config.
If you already set the right status, include the indicator in your existing
handler.

```lua
wezterm.on('update-status', function(window, pane)
  local active = window:input_passthrough_active()
  window:set_right_status(active and ' PASSTHROUGH ' or '')
end)
```
