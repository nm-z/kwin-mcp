# The cases of the tests, one line each: the case, and the reason why it is not run, if
# it is not. Reads the sources of the tests, not-run.tsv and the names that the test
# programs list. A test whose `ignore` says that another one starts it is no case.
FNR == 1 {
	helper = 0
	file = FILENAME
	sub(/.*\//, "", file)
	sub(/\.rs$/, "", file)
}
FILENAME ~ /\.rs$/ {
	if (/^#\[ignore = "(helper|invoked|host graphical socket fixture|the stand-in compositor)/) {
		helper = 1
	} else if (helper && match($0, /fn [a-z0-9_]+/)) {
		started[file "::" substr($0, RSTART + 3, RLENGTH - 3)]
		helper = 0
	}
	next
}
FILENAME ~ /not-run\.tsv$/ {
	if (!/^#/) reason[$1] = substr($0, length($1) + 2)
	next
}
{ known[$1] }
!($1 in started) { print $1 "\t" reason[$1] }
END {
	for (name in reason) {
		if (name in known) continue
		print "ci/not-run.tsv names no test: " name > "/dev/stderr"
		exit 1
	}
}
