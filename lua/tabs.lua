-- Returns the tabs of each editor group, ready to be drawn by the client.
--
-- A tab is a buffer, not a `:tabnew` tabpage, and a Neovim window holds exactly one
-- buffer with no history of the ones it showed, so the list of a group's tabs is client
-- state: it arrives here as the buffers the client has seen in that window, oldest first.
-- This function is what decides which of them still exist, adds the one the window shows
-- now if the client has not seen it yet, and names them.
--
-- The colours travel with the reply for the same reason the statusline's do: the client
-- draws the strip itself, so it needs the colours, not highlight ids it has no attribute
-- definition for.
--
-- Takes a list of groups: { { window = n, buffers = { n, ... } }, ... }
-- Returns JSON: { tab = <style>, selected = <style>, fill = <style>, windows = {
-- { window = n, current = n, tabs = { { buffer = n, name = s, modified = b }, ... } },
-- ... } }
local groups = ...

local function color(value)
  if type(value) ~= 'number' or value < 0 then
    return nil
  end
  return value
end

-- Attributes inherit from Normal, so an unset foreground does not disappear.
local normal = vim.api.nvim_get_hl(0, { name = 'Normal', link = false })

local function style_of(name)
  local ok, definition = pcall(vim.api.nvim_get_hl, 0, { name = name, link = false })
  if not ok then
    definition = {}
  end

  return {
    fg = color(definition.fg) or color(normal.fg),
    bg = color(definition.bg) or color(normal.bg),
    special = color(definition.sp),
    bold = definition.bold or false,
    italic = definition.italic or false,
    underline = definition.underline or definition.undercurl or definition.underdotted
      or definition.underdashed or definition.underdouble or false,
    strikethrough = definition.strikethrough or false,
  }
end

local result = {
  tab = style_of('TabLine'),
  selected = style_of('TabLineSel'),
  fill = style_of('TabLineFill'),
  windows = {},
}

-- Whether a buffer can be a tab of a group it is not showing.
--
-- A buffer exists for more reasons than a file: a directory listing, a terminal, a
-- `:help` page, a prompt. None of them is something to come back to, and a listing in
-- particular is a new buffer per directory, so keeping them would grow a blank tab for
-- every one the window ever looked at. The buffer the window shows is always a tab: it
-- is what the strip has to say the group is on.
local function is_file_buffer(buffer)
  if vim.bo[buffer].buftype ~= '' then
    return false
  end
  return vim.api.nvim_buf_get_name(buffer) ~= '' or vim.bo[buffer].modified
end

for _, group in ipairs(groups) do
  local window = group.window

  if vim.api.nvim_win_is_valid(window) then
    local current = vim.api.nvim_win_get_buf(window)
    local buffers = {}

    for _, buffer in ipairs(group.buffers or {}) do
      -- `:bd` and `:bw` both leave a buffer behind: the first unlists it, the second wipes
      -- it. A buffer that is neither valid nor listed is not a tab any more.
      if
        vim.api.nvim_buf_is_valid(buffer)
        and vim.bo[buffer].buflisted
        and (buffer == current or is_file_buffer(buffer))
      then
        buffers[#buffers + 1] = buffer
      end
    end

    -- The buffer the window shows is a tab of the group whether or not the client has
    -- seen it there before: `:e`, `:bnext` and anything else the user types land here.
    local known = false
    for _, buffer in ipairs(buffers) do
      if buffer == current then
        known = true
        break
      end
    end
    if not known then
      buffers[#buffers + 1] = current
    end

    local tabs = {}
    for _, buffer in ipairs(buffers) do
      local name = vim.api.nvim_buf_get_name(buffer)
      if name == '' then
        name = '[No Name]'
      else
        -- A directory buffer is named with a separator on the end, which leaves the tail
        -- empty: the name to show is the directory's own.
        name = vim.fn.fnamemodify(name, ':t')
        if name == '' then
          name = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buffer), ':h:t')
        end
      end

      local loaded = vim.api.nvim_buf_is_loaded(buffer)
      tabs[#tabs + 1] = {
        buffer = buffer,
        name = name,
        modified = loaded and vim.bo[buffer].modified or false,
      }
    end

    result.windows[#result.windows + 1] = {
      window = window,
      current = current,
      tabs = tabs,
    }
  end
end

return vim.json.encode(result)
