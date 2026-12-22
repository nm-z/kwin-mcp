# Runs in the builder, with the workspace as /build and the commit in /build/source.
#
#	programs	what the machines need, as it lies in their /build, and the list of cases
#	check		clippy and fmt
SHELL := /usr/bin/bash
.SHELLFLAGS := -euo pipefail -c
export CARGO_HOME := /build/cargo
export CARGO_TARGET_DIR := /build/target
export CARGO_TERM_COLOR := never
export CARGO_INCREMENTAL := 0
export CARGO_PROFILE_DEV_DEBUG := 0
export KWIN_MCP_BUILD_NUMBER := 1
to := /build/programs

.PHONY: programs check
programs:
	cargo test --locked --no-run --message-format=json-render-diagnostics > /build/built.json
	mkdir -p $(to)/tests $(to)/unit $(to)/target/debug $(to)/target/tmp $(to)/source
	jq -r 'select(.reason == "compiler-artifact" and .executable != null) | [.executable, (if .target.kind == ["test"] then "tests/" elif .profile.test then "unit/" else "target/debug/" end) + .target.name] | @tsv' /build/built.json \
		| while read -r program name; do cp "$$program" "$(to)/$$name"; done
	git archive HEAD | tar -x -C $(to)/source
	cd $(to) && for program in tests/* unit/*; do \
		case $$program in unit/*) "./$$program" --list --format terse | grep ": test$$" > /dev/null || continue; echo "$$program"; words=--ignored;; *) words=--include-ignored;; esac; \
		"./$$program" --list --format terse $$words | sed -n "s|^\(.*\): test$$|$${program#tests/}::\1|p"; \
	done > /build/listed
	awk -f ci/cases.awk tests/*.rs ci/not-run.tsv /build/listed > /build/cases
	wc -l < /build/cases

check:
	cargo fmt --all -- --check
	cargo clippy --locked --all-targets

# The case that counts paste dialogs (#1111), and nothing else.
.PHONY: count
count:
	cargo test --locked --no-run --test paste_dialog_count_e2e --message-format=json-render-diagnostics > /build/built.json
	mkdir -p $(to)/tests $(to)/target/debug $(to)/target/tmp $(to)/source
	jq -r 'select(.reason == "compiler-artifact" and .executable != null) | [.executable, (if .target.kind == ["test"] then "tests/" else "target/debug/" end) + .target.name] | @tsv' /build/built.json \
		| while read -r program name; do cp "$$program" "$(to)/$$name"; done
	git archive HEAD | tar -x -C $(to)/source
	$(to)/tests/paste_dialog_count_e2e --list --format terse --include-ignored | sed -n 's/^\(.*\): test$$/paste_dialog_count_e2e::\1/p' > /build/cases
	cat /build/cases
