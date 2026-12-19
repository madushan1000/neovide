-- Returns the statusline of each given window, ready to be drawn by the client.
--
-- Under a client owned layout Neovim sends no statusline rows, so the client draws them.
-- Rather than asking the client to resolve highlight ids, every run carries the colours it
-- should be drawn with: a highlight id is no use to a client that has no attribute
-- definition for it, and `hl_group_set` is not guaranteed to have arrived.
--
-- Returns JSON: { statusline = <style>, separator = <style>, fill = s, windows = {
-- { window = n, runs = { { text = s,
-- style = <style> }, ... } }, ... } }
local windows = ...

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

-- The character Neovim uses for a vertical split, so the separator matches whatever the
-- user configured.
local fill = '│'
for name, value in string.gmatch(vim.o.fillchars, '([%w]+):([^,]+)') do
  if name == 'vert' then
    fill = value
    break
  end
end

-- The statusline of a window that does not have the focus uses the "not current"
-- groups, the way Neovim swaps them when it draws the statusline itself.
local current = vim.api.nvim_get_current_win()
local inactive = {
  StatusLine = 'StatusLineNC',
  StatusLineTerm = 'StatusLineTermNC',
}

local result = {
  statusline = style_of('StatusLine'),
  separator = style_of('WinSeparator'),
  fill = fill,
  windows = {},
}

for _, win in ipairs(windows) do
  -- The list comes from the client's tree, which can still name a window Neovim closed
  -- before the request arrived. Neovim is the one that decides, and asking about a window
  -- that is gone fails the whole reply instead of dropping one statusline.
  if vim.api.nvim_win_is_valid(win) then
    local statusline = vim.wo[win].statusline
    if statusline == '' then
      statusline = vim.o.statusline
    end

    local ok, evaluated = pcall(vim.api.nvim_eval_statusline, statusline, {
      winid = win,
      highlights = true,
    })

    if ok then
      local text = evaluated.str or ''
      local highlights = evaluated.highlights or {}
      local runs = {}
      local styles = {}

      local function push(group, from, to)
        if from > to then
          return
        end
        if win ~= current and inactive[group] then
          group = inactive[group]
        end
        styles[group] = styles[group] or style_of(group)
        runs[#runs + 1] = { text = string.sub(text, from, to), style = styles[group] }
      end

      if #highlights == 0 then
        push('StatusLine', 1, #text)
      else
        for i, highlight in ipairs(highlights) do
          local to = (highlights[i + 1] and highlights[i + 1].start) or #text
          push(highlight.group, highlight.start + 1, to)
        end
      end

      result.windows[#result.windows + 1] = { window = win, runs = runs }
    end
  end
end

return vim.json.encode(result)
