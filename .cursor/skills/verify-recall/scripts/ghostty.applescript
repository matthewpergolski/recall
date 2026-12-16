-- Drive one Ghostty window. Never quits Ghostty and never closes a window
-- whose id was not passed in.
on run argv
	if (count of argv) is 0 then error "usage: new-window|send-key|pid|exists|label|close"
	set mode to item 1 of argv
	if mode is "new-window" then
		return newWindow(argv)
	else if mode is "send-key" then
		sendKey(item 2 of argv, item 3 of argv)
	else if mode is "pid" then
		return terminalPid(item 2 of argv) as text
	else if mode is "exists" then
		if windowExists(item 2 of argv) then return "yes"
		return "no"
	else if mode is "label" then
		labelWindow(item 2 of argv, item 3 of argv)
	else if mode is "close" then
		closeWindow(item 2 of argv)
	else
		error "unknown mode " & mode
	end if
end run

on newWindow(argv)
	set cmd to item 2 of argv
	set workdir to item 3 of argv
	set envList to {}
	if (count of argv) > 3 then
		repeat with i from 4 to (count of argv)
			set end of envList to item i of argv
		end repeat
	end if
	tell application "Ghostty"
		set cfg to new surface configuration
		set command of cfg to cmd
		set initial working directory of cfg to workdir
		set wait after command of cfg to true
		if (count of envList) > 0 then
			set environment variables of cfg to envList
		end if
		set w to new window with configuration cfg
		return id of w
	end tell
end newWindow

on terminalOf(wid)
	tell application "Ghostty"
		set w to first window whose id is wid
		return focused terminal of selected tab of w
	end tell
end terminalOf

on sendKey(wid, keyName)
	set t to terminalOf(wid)
	tell application "Ghostty"
		focus t
		send key keyName action press to t
		send key keyName action release to t
	end tell
end sendKey

on terminalPid(wid)
	set t to terminalOf(wid)
	tell application "Ghostty" to return pid of t
end terminalPid

on windowExists(wid)
	tell application "Ghostty"
		try
			set w to first window whose id is wid
			return true
		on error
			return false
		end try
	end tell
end windowExists

on labelWindow(wid, titleText)
	set t to terminalOf(wid)
	tell application "Ghostty"
		set name override of t to titleText
	end tell
end labelWindow

on closeWindow(wid)
	tell application "Ghostty"
		try
			set w to first window whose id is wid
			close window w
		end try
	end tell
end closeWindow
