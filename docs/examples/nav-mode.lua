-- 移動モード (nav): j/k でセッションとホストをまたいでタブを動く。Enter で端末に入る。
-- Ctrl+Esc で移動モードに戻る。Alt+J / Alt+K は端末の中からでも動いて移動モードに入る。
-- 起動時から移動モードにするには omarex の settings.json に "initial_key_mode": "nav"。

rex.mode("nav", { exclusive = true })

local function move_then_nav(action)
  return function()
    rex.client.queue(action, { scope = "all" })
    rex.client.queue("client.mode.enter", { name = "nav" })
  end
end

rex.action{ name = "nav_next", title = "Next Tab (Enter Nav Mode)",
  run = move_then_nav("client.tab.next") }
rex.action{ name = "nav_previous", title = "Previous Tab (Enter Nav Mode)",
  run = move_then_nav("client.tab.previous") }

rex.bind("alt+j", "nav_next")
rex.bind("alt+k", "nav_previous")
rex.bind("ctrl+escape", "client.mode.enter", { name = "nav" })

rex.bind("nav/j", "client.tab.next", { scope = "all" })
rex.bind("nav/k", "client.tab.previous", { scope = "all" })
rex.bind("nav/enter", "client.mode.exit")
rex.unbind("nav/escape")

-- リンクのヒント: 画面内の URL とファイルパスにラベルを出す。f で開く、Shift+F でコピー。
rex.bind("nav/f", "pane.hints")
rex.bind("nav/shift+f", "pane.hints", { action = "copy" })
