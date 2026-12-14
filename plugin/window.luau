--!strict
tern.command({
	id = "open",
	title = "Open Matrix",
	icon = "message",
	run = function(cx)
		cx.layout:new_tab({ command = "maternix" })
	end,
})
