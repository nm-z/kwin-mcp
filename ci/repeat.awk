# The summary of repeated cases, from the results of all jobs. Ends with 1 unless each
# one passed each time.
BEGIN { FS = "\t" }
{
	if (!($3 in runs)) order[++count] = $3
	runs[$3]++
	seconds[$3] = seconds[$3] (runs[$3] > 1 ? ", " : "") $2
	if ($1 == "ok") passed[$3]++
	else notes[$3] = notes[$3] "<br>" $1 ": " $4
}
END {
	print "| Case | Passed | Seconds | |\n|---|---|---|---|"
	for (i = 1; i <= count; i++) {
		name = order[i]
		print "| " name " | " passed[name] + 0 " of " times " | " seconds[name] " | " substr(notes[name], 5) " |"
		if (passed[name] != times) bad = 1
	}
	exit bad || !count
}
