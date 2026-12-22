# To use ext-windows tabs

```bash
git clone https://github.com/madushan1000/neovim -b ext-windows
cd neovim
make CMAKE_BUILD_TYPE=RelWithDebInfo CMAKE_EXTRA_FLAGS="-DCMAKE_INSTALL_PREFIX=$HOME/.local"
make install
cd ..

git clone https://github.com/madushan1000/neovide -b ext-windows
cd neovide
cargo build --release
cp target/release/neovide ~/.local/bin
```
and make sure `~/.local/bin` is in path

Beware that I asked deepseek v4.1 flash to fuck with neovide and neovim until this feature started working. So I can't promise nothing is broken.

You can have a native gui tabline, you can drag drop these tabs outside of the neovide window to create a new window with tabs, or reorder tabs on the same window.
There are a few keybinds you can use to move tabs around, move between gui windows and splits. Nothing is bound by default.

```lua

-- Tab strip (a GUI that owns the window layout, e.g. neovide with ext_windows)
--
-- A "tab" is a buffer this window has shown, drawn on the strip above it: not a
-- |tabpage|. Nvim names the gesture and the client carries it out, so these are
-- ordinary mappings. The letters follow the `CTRL-W` family they sit beside:
--   <C-w>gw / gW  walk the strip      (cf. <C-w>w / <C-w>W walking windows)
--   <C-w>g1..g9   the tab at N        (cf. {count}gt)
--   <C-w>gc       close the tab       (cf. <C-w>c closing the window)
--   <C-w>gL / gH  move the tab to the next/previous split (cf. <C-w>L / <C-w>H)
--   <C-w>g> / g<  move the tab to the next/previous GUI window
--   <C-w>gd       detach the tab into a GUI window of its own (cf. <C-w>T)
local function layout_is_owned()
    for _, ui in ipairs(vim.api.nvim_list_uis()) do
        if ui.ext_windows then
            return true
        end
    end
    return false
end

local warned_no_strip = false

--- Wraps a strip request so a session without one says so once instead of erroring on a key.
local function strip(request)
    return function()
        if not layout_is_owned() then
            if not warned_no_strip then
                warned_no_strip = true
                vim.notify("The tab strip belongs to a GUI that owns the window layout",
                    vim.log.levels.WARN)
            end
            return
        end
        request()
    end
end

vim.keymap.set("n", "<C-w>gw", strip(function() vim.api.nvim_ui_tab_next(0) end),
    { desc = "Next tab" })
vim.keymap.set("n", "<C-w>gW", strip(function() vim.api.nvim_ui_tab_previous(0) end),
    { desc = "Previous tab" })
for position = 1, 9 do
    vim.keymap.set("n", "<C-w>g" .. position,
        strip(function() vim.api.nvim_ui_tab_select(0, position) end),
        { desc = "Tab " .. position })
end
vim.keymap.set("n", "<C-w>gc", strip(function() vim.api.nvim_ui_tab_close(0) end),
    { desc = "Close tab" })
vim.keymap.set("n", "<C-w>gd", strip(function() vim.api.nvim_ui_tab_detach(0) end),
    { desc = "Detach tab into its own window" })
vim.keymap.set("n", "<C-w>gL", strip(function() vim.api.nvim_ui_tab_move(0, "next-window") end),
    { desc = "Move tab to next split" })
vim.keymap.set("n", "<C-w>gH", strip(function() vim.api.nvim_ui_tab_move(0, "previous-window") end),
    { desc = "Move tab to previous split" })
vim.keymap.set("n", "<C-w>g>", strip(function() vim.api.nvim_ui_tab_move(0, "next-canvas") end),
    { desc = "Move tab to next GUI window" })
vim.keymap.set("n", "<C-w>g<", strip(function() vim.api.nvim_ui_tab_move(0, "previous-canvas") end),
    { desc = "Move tab to previous GUI window" })
```

# Neovide

[![Discord](https://img.shields.io/discord/896132176091955261?style=flat&logo=discord)](https://discord.gg/SjFpZdQys6) [![Chat on Matrix](https://matrix.to/img/matrix-badge.svg)](https://matrix.to/#/#neovide:matrix.org) [![Discussions](https://img.shields.io/badge/GitHub-Discussions-green?logo=github)](https://github.com/neovide/neovide/discussions)

<img align="left" src="website/docs/assets/neovide-128x128.png">

This is a simple graphical user interface for [Neovim](https://github.com/neovim/neovim) (an
aggressively refactored and updated Vim editor). Where possible there are some graphical
improvements, but functionally it should act like the terminal UI.

To checkout all the **cool features**, **installation instructions**, **configuration settings** and
much more, head on over to [neovide.dev](https://neovide.dev).

<br>

<div align="center">
    <img src="website/docs/assets/BasicScreenCap.png" alt="Screenshot of Neovide">
    <em>Screenshot of Neovide running on Windows</em>
</div>

## Installation

Neovide requires Neovim **0.12+**

Pre-built releases for macOS, Windows and Linux are published on the
[GitHub Releases page](https://github.com/neovide/neovide/releases) and each release includes signed
installers or AppImage builds. For detailed package-manager commands, verification steps and build
from source instructions, see the [installation guide on neovide.dev](https://neovide.dev/installation.html)

## Getting help

Neovide is maintained in spare time, so please be patient when asking for support. Depending on your
question:

- Use the [issue tracker](https://github.com/neovide/neovide/issues) for reproducible bugs or crash reports.
- Open a thread in [GitHub Discussions](https://github.com/neovide/neovide/discussions) for general
  questions, tips, or feature ideas.
- Chat in real time on [Discord](https://discord.gg/SjFpZdQys6) or on
  [Matrix](https://matrix.to/#/#neovide:matrix.org) if you want help from other community members.

Discussions and chat are better suited to questions or workflow brainstorming, while the issue
tracker works best for actionable bugs.

## Supporting the Project

If you use and like Neovide, please consider
[sponsoring the project on GitHub](https://github.com/sponsors/neovide). Funding helps pay for
code-signing certificates, cross-platform hardware and the time maintainers spend supporting users.
There are tiers for individuals and teams, and one-time contributions are welcome too.

[Read more about sponsoring Neovide](https://neovide.dev/sponsor.html).

## License

Licensed under [MIT](./LICENSE).
