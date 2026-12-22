# The result of one case, from the files its machine left: what the service manager said
# (`result`) and what the test printed (`log`). Prints result, seconds, case and a note.
#
#	ok	it ran and passed
#	FAILED	it ran and did not pass
#	LATE	its time was over
#	GONE	the machine ended without a result, or no test has the name
#	skipped	the test itself said that something is missing
FILENAME ~ /\/result$/ { service = $1; status = $2; next }
/^running [0-9]+ tests?$/ { ran = $2 }
/finished in [0-9.]+s$/ { seconds = $NF; sub(/s$/, "", seconds) }
/skipped: |; skipping$/ && !skipped { skipped = $0; sub(/.*skipped: /, "", skipped) }
panicked { note = $0; panicked = 0 }
/ panicked at / && !place { place = $0; sub(/.* panicked at /, "", place); panicked = 1 }
END {
	if (service == "exit-code" && (status == 124 || status == 137)) result = "LATE"
	else if (service == "" || !ran) result = "GONE"
	else if (service != "success") result = "FAILED"
	else if (skipped) result = "skipped"
	else result = "ok"
	if (result == "ok") note = ""
	else if (result == "skipped") note = skipped
	else note = service " " status " " place " " note
	gsub(/[\t|`]/, " ", note)
	printf "%s\t%.0f\t%s\t%s\n", result, seconds, name, substr(note, 1, 300)
}
