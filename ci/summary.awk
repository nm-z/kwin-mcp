# The summary of a run, from the list of cases and the results of all jobs. ASKED is a
# pattern for the cases that were to run. Ends with 1 unless each of them has passed.
BEGIN { FS = "\t" }
FNR == NR {
	if ($1 !~ ENVIRON["ASKED"]) { others++; next }
	order[++count] = $1
	if ($2 != "") { result[$1] = "not run"; note[$1] = $2 }
	next
}
{
	result[$3] = $1 == "skipped" ? "not run" : $1
	seconds[$3] = $2
	note[$3] = $4
}
function class(name) {
	return result[name] == "ok" || result[name] == "not run" ? result[name] : "failed"
}
function table(kind, i, name) {
	print "| Case | Result | Seconds | |\n|---|---|---|---|"
	for (i = 1; i <= count; i++) {
		name = order[i]
		if (class(name) == kind) print "| " name " | " result[name] " | " seconds[name] " | " note[name] " |"
	}
	print ""
}
END {
	for (i = 1; i <= count; i++) {
		if (!(order[i] in result)) { result[order[i]] = "GONE"; note[order[i]] = "its job left no result" }
		total[class(order[i])]++
	}
	print "## Desktop tests: " total["ok"] + 0 " passed, " total["failed"] + 0 " failed, " total["not run"] + 0 " not run\n"
	if (others) print others " desktop cases were not asked for. A line `Cases: PATTERN` in the text of the pull request names some for the next push.\n"
	if (total["failed"]) { print "### Failed\n"; table("failed") }
	if (total["not run"]) { print "### Not run\n"; table("not run") }
	if (total["ok"]) { print "<details><summary>Passed</summary>\n"; table("ok"); print "</details>" }
	exit total["failed"] > 0 || !count
}
