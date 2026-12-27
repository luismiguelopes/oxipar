-- The window of the Finder actions: shows the progress of a job, lets it be stopped and
-- shows the result. The work is done by oxipar, started by helper.sh, which is in the
-- same folder as this app. OXIPAR_JOB is the directory of the job.

on run
	-- Not `system attribute`, which garbles names that are not ASCII.
	set job to do shell script "printenv OXIPAR_JOB || true"
	if job is "" then
		display alert "PAR2 actions for Finder" message "Right-click files in Finder and choose Quick Actions."
		return
	end if
	set progress total steps to 100
	set progress completed steps to 0
	set progress description to "PAR2"
	set progress additional description to "Starting…"
	try
		runJob(job)
	on error message_ number code
		helper("stop", {job})
		if code is not -128 then display alert "The PAR2 action failed" message message_ & " (" & code & ")" as critical
	end try
	helper("finish", {job})
end run

on runJob(job)
	repeat
		set state to helper("start", {job})
		if state is "started" then waitFor(job)
		set {resultKind, heading, details} to {helper("kind", {job}), helper("heading", {job}), helper("details", {job})}
		if showResult(resultKind, heading, details) is false then exit repeat
		if resultKind is "unavailable" then
			helper("remove", {})
			exit repeat
		end if
		helper("repair", {job})
	end repeat
end runJob

-- Runs one command of helper.sh and returns its output.
on helper(command, arguments)
	set line_ to "/bin/sh " & quoted form of (POSIX path of (path to me) & "../helper.sh") & " " & command
	repeat with argument in arguments
		set line_ to line_ & " " & quoted form of (argument as text)
	end repeat
	return do shell script line_
end helper

on waitFor(job)
	set stopping to false
	repeat
		try
			set state to paragraphs of helper("progress", {job})
			if item 1 of state is "ended" then return
			if (count of state) > 2 then
				set progress completed steps to (item 2 of state) as integer
				set progress description to item 3 of state
				if not stopping and (count of state) > 3 then set progress additional description to item 4 of state
			end if
			delay 0.3
		on error message_ number code
			-- The Stop button, or Quit.
			if code is not -128 then error message_ number code
			set stopping to true
			set progress additional description to "Stopping…"
			helper("stop", {job})
		end try
	end repeat
end waitFor

-- Returns whether the user chose to go on: to repair, or to remove the actions. That is
-- never the default button, which a key pressed for another window could trigger.
on showResult(resultKind, heading, details)
	set progress completed steps to 100
	set progress additional description to "Finished."
	tell me to activate
	if resultKind is "repairable" then
		set answer to display alert heading message details buttons {"Repair", "Close"} default button "Close" as warning
	else if resultKind is "unavailable" then
		set answer to display alert heading message details buttons {"Remove from Finder", "Close"} default button "Close" as warning
	else if resultKind is "ok" then
		display alert heading message details buttons {"Close"} default button "Close"
		return false
	else
		display alert heading message details buttons {"Close"} default button "Close" as critical
		return false
	end if
	return button returned of answer is not "Close"
end showResult
