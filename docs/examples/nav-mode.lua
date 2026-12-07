-- Navigation mode: moving between tabs is the default, typing is the exception.
--
--   j / k, Tab / Shift+Tab  next / previous tab, across sessions and hosts (sidebar order)
--   h / l        previous / next pane in the current tab
--   Enter        leave the mode and type into the terminal
--   Ctrl+Esc     back to navigation mode
--   Alt+J/Alt+K  move from inside the terminal, and land in navigation mode
--   f / Shift+F  link hints: open / copy a URL or file path shown in the pane
--
-- To start in this mode, add "initial_key_mode": "nav" to ~/.config/omarex/settings.json.

rex.mode("nav", { exclusive = true })

rex.bind("ctrl+escape", "client.mode.enter", { name = "nav" })
rex.bind("alt+j", "client.tab.next", { scope = "all", enter_mode = "nav" })
rex.bind("alt+k", "client.tab.previous", { scope = "all", enter_mode = "nav" })

rex.bind("nav/j", "client.tab.next", { scope = "all" })
rex.bind("nav/k", "client.tab.previous", { scope = "all" })
rex.bind("nav/tab", "client.tab.next", { scope = "all" })
rex.bind("nav/shift+tab", "client.tab.previous", { scope = "all" })
rex.bind("nav/h", "pane.focus_previous")
rex.bind("nav/l", "pane.focus_next")
rex.bind("nav/enter", "client.mode.exit")
rex.bind("nav/f", "pane.hints")
rex.bind("nav/shift+f", "pane.hints", { action = "copy" })

-- Escape does nothing in the mode, so it cannot be left by accident.
rex.unbind("nav/escape")
