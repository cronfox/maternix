--!strict

-- Program icons only accept built-in glyphs. Replace the glyph on Matrix
-- panes, keeping Tern's tile and attention badge.
tern.chrome.program_icon("maternix", "message")

local panes: { [number]: boolean } = {}
local function mark(pane: number, active: boolean)
	if (panes[pane] == true) == active then
		return
	end
	panes[pane] = if active then true else nil
	local selectors = {}
	for id in panes do
		local attr = `[data-pane='{id}'][data-icon='message']`
		table.insert(selectors, `.tn-dk-c{attr} .tn-dk-g`)
		table.insert(selectors, `.tn-face{attr}`)
	end
	local css = if #selectors == 0 then "" else table.concat(selectors, ",") .. [[ {
		background-color: currentColor;
		mask-image: url(matrix.svg);
		mask-position: center;
		mask-size: 80% 80%;
		mask-repeat: no-repeat;
		> svg { opacity: 0; }
	}]]
	tern.css("matrix-icon", css)
end

tern.on("window_start", function(cx)
	for _, pane in cx.session:panes() do
		if pane.program == "maternix" then
			mark(pane.pane, true)
		end
	end
end)
tern.on("command_started", function(ev)
	local command = ev.line:match("^%s*(%S+)")
	if command and (command == "maternix" or command:match("/maternix$")) then
		mark(ev.pane, true)
	end
end)
tern.on("command_finished", function(ev) mark(ev.pane, false) end)
tern.on("pane_closed", function(ev) mark(ev.pane, false) end)

tern.command({
	id = "open",
	title = "Open Matrix",
	icon = "matrix",
	run = function(cx)
		local pane = cx.layout:new_tab({ command = "maternix" })
		if pane then
			mark(pane, true)
		end
	end,
})
