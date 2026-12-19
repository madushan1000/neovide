-- Gives a torn-off tab a window of its own and returns its handle.
--
-- A canvas only ever gains windows by taking them from another one, so a buffer that is to
-- be shown in an OS window of its own needs a Neovim window first: the source window is
-- split here, the new window takes the buffer, and the client moves it onto the canvas that
-- opened for it. The window never appears beside its source, because the client places it by
-- the split event rather than by Neovim's position for it.
local window, buffer = ...

vim.api.nvim_set_current_win(window)
vim.cmd('split')
local torn = vim.api.nvim_get_current_win()
vim.api.nvim_win_set_buf(torn, buffer)

return torn
