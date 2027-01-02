-- Each trial gets its own copy of this config in a fresh directory.
local w = require 'wezterm'
local spec = w.json_parse(os.getenv 'WT_PERF_SPEC')
local kind = spec.kind
local spans, timers = {}, {}
local macos = w.target_triple:find('darwin', 1, true) ~= nil
local pending, started, expected_width, start_time

local function now()
  return tonumber(w.time.now():format_utc '%s.%f')
end

local function record(name, data)
  local path = w.config_dir .. '/' .. name
  local f = assert(io.open(path .. '.tmp', 'w'))
  f:write(w.json_encode(data))
  f:close()
  assert(os.rename(path .. '.tmp', path))
end

local function complete()
  spans[#spans + 1] = (now() - started) * 1000
  pending = nil
end

-- Keep the six original probe conditions free of custom title callbacks.
if kind == 'switch' or kind == 'title' then
  w.on('format-tab-title', function(tab, tabs, panes, config, hover, width)
    local name = tab.tab_title ~= '' and tab.tab_title or tab.active_pane.title
    return {
      { Background = { Color = tab.is_active and '#4ea824' or '#5c6d74' } },
      { Foreground = { Color = '#FFFFFF' } },
      { Text = ' ' .. w.truncate_right(name, math.max(width - 1, 1)) },
    }
  end)
  w.on('format-window-title', function(tab, pane, tabs)
    if tab and pending then
      if (kind == 'switch' and pending == tab.tab_index)
          or (kind == 'title' and pending == tab.tab_title) then
        complete()
      end
    end
    if tab and pane then
      return string.format('[%d/%d] %s', tab.tab_index + 1, #tabs, pane.title)
    end
  end)
elseif kind == 'echo' then
  -- An event avoids the 10 ms polling error of reading the screen.
  w.on('user-var-changed', function(window, pane, name, value)
    if name == 'wtperf' and pending == value then
      complete()
    end
  end)
elseif kind == 'reload' then
  w.on('window-config-reloaded', function(window)
    if pending and window:effective_config().status_update_interval == pending then
      complete()
    end
  end)
elseif kind == 'resize' then
  w.on('window-resized', function(window)
    if pending and window:get_dimensions().pixel_width == expected_width then
      complete()
    end
  end)
end

-- A worker's write can return with data still buffered by ConPTY.
-- Wait until the marker has actually reached the terminal model.
local function wait_for(panes, marker, callback)
  local seen = {}
  local function poll()
    for i, pane in ipairs(panes) do
      if not seen[i] then
        if not pane:get_lines_as_text():find(marker, 1, true) then
          w.time.call_after(0.01, poll)
          return
        end
        seen[i] = true
      end
    end
    callback()
  end
  poll()
end

w.on('gui-startup', function(cmd)
  local first, pane, win = w.mux.spawn_window(cmd)
  local panes, tabs = { pane }, { first }
  for i = 2, spec.tabs do
    tabs[i], panes[i] = win:spawn_tab { args = cmd.args }
  end
  first:activate()
  if kind == 'split' then
    panes[2] = pane:split { direction = 'Right', args = cmd.args }
    for i = 1, 2 do
      panes[i + 2] = panes[i]:split { direction = 'Bottom', args = cmd.args }
    end
  end

  local initial = {}
  local function finish(elapsed)
    local history, flow = 0, 0
    for i, p in ipairs(panes) do
      local d = p:get_dimensions()
      history = history + d.scrollback_rows - d.viewport_rows
      if spec.live and i > 1 then
        local advanced = d.physical_top - initial[i]
        if advanced <= 0 then
          -- An error raised here would only show up as a timeout.
          record('result.json', { error = 'Background output stalled in tab ' .. i })
          return
        end
        flow = flow + advanced
      end
    end
    record('result.json', {
      elapsed_ms = elapsed, history = history, background_lines = flow,
      spans = spans, timers = timers,
    })
  end

  local function begin()
    local gui = win:gui_window()
    local d = gui:get_dimensions()
    for i, p in ipairs(panes) do
      initial[i] = p:get_dimensions().physical_top
    end
    record('ready.json', {
      version = w.version, width = d.pixel_width, height = d.pixel_height,
      dpi = d.dpi, panes = #panes, tabs = #tabs,
    })
    local timed = {
      monitor = true, styled = true, switch = true, title = true, resize = true,
      echo = true, reload = true, scroll = true,
    }
    if kind == 'startup' then
      finish(nil)
    elseif kind == 'churn' then
      -- Use a fixed number of tabs so that memory growth is comparable.
      local args = { table.unpack(cmd.args) }
      args[#args - 4] = 'churn-tab'
      local function cycle()
        if #spans == spec.cycles then
          finish((now() - start_time) * 1000)
          return
        end
        pending = true
        started = now()
        win:spawn_tab { args = args }
        local function closed()
          if #win:tabs() > 1 then
            w.time.call_after(0.01, closed)
            return
          end
          complete()
          w.time.call_after(0.05, cycle)
        end
        closed()
      end
      start_time = now()
      cycle()
    elseif timed[kind] then
      local interval = kind == 'switch' and 0.1 or 0.05
      local start = now()
      local prev = start
      local function tick()
        local t = now()
        timers[#timers + 1] = (t - prev - interval) * 1000
        prev = t
        if not pending then
          local unmatched = kind == 'monitor' or kind == 'styled' or kind == 'scroll'
          if t - start >= spec.seconds and (#spans > 0 or unmatched) then
            finish((t - start) * 1000)
            return
          end
          local n = #spans + 1
          if kind == 'switch' then
            pending = n % #tabs
            started = now()
            tabs[pending + 1]:activate()
          elseif kind == 'title' then
            pending = 'test ' .. n
            started = now()
            first:set_title(pending)
          elseif kind == 'echo' then
            pending = tostring(n)
            started = now()
            pane:send_text(pending .. '\r')
          elseif kind == 'reload' then
            pending = 1000 + n
            started = now()
            gui:set_config_overrides { status_update_interval = pending }
          elseif kind == 'scroll' then
            -- Go back and forth over the same pages to exercise cached lines.
            local up = math.floor((#timers - 1) / 10) % 2 == 0
            gui:perform_action(w.action.ScrollByPage(up and -1 or 1), pane)
          elseif kind == 'resize' then
            expected_width = n % 2 == 1 and math.floor(d.pixel_width * 0.75) or d.pixel_width
            if macos then
              -- Windows are sized in points, which are 2 pixels on Retina displays.
              expected_width = expected_width - expected_width % 2
            end
            pending = true
            started = now()
            gui:set_inner_size(expected_width, d.pixel_height)
          end
        end
        w.time.call_after(interval, tick)
      end
      w.time.call_after(interval, tick)
    else
      started = now()
      for _, p in ipairs(panes) do
        p:send_text('go\r')
      end
      wait_for(panes, 'WTPERF_DONE', function()
        if kind ~= 'clear' then
          finish((now() - started) * 1000)
          return
        end
        -- Let the full history show up in the memory timeline first.
        w.time.call_after(0.3, function()
          started = now()
          for _, p in ipairs(panes) do
            p:inject_output '\x1b[3J'
          end
          local function cleared()
            for _, p in ipairs(panes) do
              local size = p:get_dimensions()
              if size.scrollback_rows > size.viewport_rows then
                w.time.call_after(0.01, cleared)
                return
              end
            end
            finish((now() - started) * 1000)
          end
          cleared()
        end)
      end)
    end
  end

  wait_for(panes, 'WTPERF_READY', function()
    if spec.live then
      for i = 2, #panes do
        record('flow-' .. panes[i]:pane_id(), spec.flood and 'flood' or 'paced')
      end
    end
    if kind == 'startup' then
      begin()
    else
      w.time.call_after(spec.live and 1 or 0.35, begin)
    end
  end)
end)

-- Large fonts that come with the OS. The default font is built into WezTerm,
-- so it doesn't show how the data of system fonts is held.
local font
if kind == 'fonts' then
  font = w.font_with_fallback(macos
    and { 'Menlo', 'Hiragino Sans', 'Hiragino Mincho ProN', 'Apple Color Emoji' }
    or { 'Consolas', 'MS Gothic', 'Yu Gothic', 'Segoe UI Emoji' })
end

return {
  font = font,
  front_end = spec.renderer == 'webgpu' and 'WebGpu' or 'OpenGL',
  prefer_egl = spec.renderer == 'egl',
  check_for_updates = false,
  automatically_reload_config = false,
  exit_behavior = 'Close',
  window_close_confirmation = 'NeverPrompt',
  show_tabs_in_tab_bar = spec.show,
  hide_tab_bar_if_only_one_tab = false,
  initial_cols = 100,
  initial_rows = spec.rows,
  font_size = 12,
  scrollback_lines = spec.history,
  max_fps = 120,
}
