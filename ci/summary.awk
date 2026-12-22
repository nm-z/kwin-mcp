# The summary of a run. Reads the list of cases, the results of the last run of master,
# which may be missing, and those of all jobs of this run. ASKED is a pattern for the
# cases that were to run. Ends with 1 unless each of them has passed.
#
#	ASKED=. awk -v commit=HASH -f summary.awk cases master.tsv results-*.tsv
BEGIN { FS = "\t" }
FILENAME == "cases" {
	if ($1 !~ ENVIRON["ASKED"]) { others++; next }
	order[++count] = $1
	if ($2 != "") { result[$1] = "not run"; note[$1] = $2 }
	next
}
FILENAME == "master.tsv" { master[$3] = $1; next }
{
	result[$3] = $1 == "skipped" ? "not run" : $1
	seconds[$3] = $2
	note[$3] = $4
}
function class(name) {
	return result[name] == "ok" || result[name] == "not run" ? result[name] : "failed"
}
function before(name) {
	return !(name in master) ? "no result" : master[name] == "ok" ? "**passed**" : "red too"
}
function table(kind, i, name) {
	print "| Case | Result | Seconds | |" (kind == "failed" ? " Last run of master |" : "")
	print "|---|---|---|---|" (kind == "failed" ? "---|" : "")
	for (i = 1; i <= count; i++) {
		name = order[i]
		if (class(name) != kind) continue
		print "| " name " | " result[name] " | " seconds[name] " | " note[name] " |" (kind == "failed" ? " " before(name) " |" : "")
	}
	print ""
}
END {
	for (i = 1; i <= count; i++) {
		if (!(order[i] in result)) { result[order[i]] = "GONE"; note[order[i]] = "its job left no result" }
		total[class(order[i])]++
		if (class(order[i]) == "failed" && before(order[i]) == "**passed**") new++
	}
	print "## Desktop tests of " substr(commit, 1, 7) ": " total["ok"] + 0 " passed, " total["failed"] + 0 " failed, " total["not run"] + 0 " not run\n"
	if (new) print new " of the failed ones passed in the last run of master.\n"
	if (others) print others " desktop cases were not asked for. A line `Cases: PATTERN` in the text of the pull request names some for the next push.\n"
	if (total["failed"]) { print "### Failed\n"; table("failed") }
	if (total["not run"]) { print "### Not run\n"; table("not run") }
	if (total["ok"]) { print "<details><summary>Passed</summary>\n"; table("ok"); print "</details>" }
	exit total["failed"] > 0 || !count
}
