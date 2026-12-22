# Real-system test storage

## At GitHub

`.github/workflows/desktop.yml` builds the commit once on GitHub's standard runner and
runs clippy, fmt and the unit tests. For master and for a branch `batch-*` it runs every
case of `tests/*.rs` as well. The summary of the run names the result of each case. The
artifact `results-N` has the log of each case of job N, and the journal and the
screenshots of those that failed.

A pull request gets the desktop cases that its text names, in a line of its own. The
pattern is a regular expression for the names in the summary, and counts from the next
push on:

	Cases: browser_navigate_e2e|a_paste_of_any_size

Each case boots a virtual machine of its own with Arch Linux, a user manager and KWin,
and ends with it, so it finds nothing that another case left. `ci/Makefile` has the
steps, `ci/Dockerfile` the packages and `ci/guest/` the services of that machine. A case
may use `sudo -n` there, load modules and fill `/tmp`. It has six minutes.

- A new case needs no entry anywhere: the test programs are asked for their tests.
- A test that another one starts says so at the start of its `ignore` text: `helper`,
  `invoked`, `host graphical socket fixture` or `the stand-in compositor`.
- `ci/not-run.tsv` names the cases that need what the runner cannot have, each with its
  reason. They are shown as not run. So is a case that says `skipped: REASON` itself.
- A case that fails stays red. The summary says whether it was red in the last run of
  master, too. To read a finished run with one request, summary and all results:
  `gh run download RUN --name summary`.
- `gh workflow run repeat.yml -f run=RUN -f cases=PATTERN -f times=7` repeats desktop cases
  with the programs that a run has built, and says how often each passed. `-f beside=2` keeps
  a second machine busy on the same runner. Nothing is
  compiled for it.
- To run the failed jobs of a run again: `gh run rerun RUN --failed`.

## One file after the other

`tests/browser_navigate_e2e.rs` drives `browser_navigate` in fresh sessions
against a local HTTP server that records what Chrome asked for, so each result
is checked against the request Chrome made: one test per report of #908 without
CDP (a page that keeps ctrl+l, a page that returns it late, another window
taking focus, an address of 3000 characters) and one with CDP. Run a case with
`systemd-run --user --quiet --wait --pipe --collect --same-dir -p RuntimeMaxSec=600
--setenv=KWIN_MCP_E2E_SERVER=<binary> <test exe> --ignored --test-threads=1 NAME`;
`KWIN_MCP_E2E_EVIDENCE=<directory>` keeps a screenshot of each landed page.

`tests/link_targets_e2e.rs` serves a results page of 300 cards (relative,
absolute, fragment-only, `javascript:` and `mailto:` targets, a link without
`href`, links inside an iframe, a 3,000-character target) from 127.0.0.1 and
runs the same way. With CDP it checks that both backends of the element search,
`accessibility_tree show_links=true` (paged, every reply within 30,000
characters) and `browser_read` name the same absolute targets, and that the
page read returns no password value, cookie, storage or script text; without
CDP it checks the AT-SPI targets and the `cdp_unavailable` refusal; the third
case types over the name in Chrome's save dialog with `replace=true`.

`tests/host_browser_profile_e2e.rs` checks both kinds of session (#1070) on a
made-up host profile in a private HOME: Chrome visits a local page there that sets
a cookie and a Local Storage key, and marker files stand in for other browsers.
The default session must find neither, keep nothing for the next one and leave the
host files byte-identical; a session with `host_browser_profile` must open the page
signed in. A third case needs no desktop and reads the texts a client gets. Run it
the same way.

`tests/host_keys_e2e.rs` starts sessions of a user with made-up keys (#1147): a private
HOME with a file for each name of `host_keys_for`, an SSH agent and an SSH server of
its own, and a socket and a live database at the top of HOME, for which a session gets
a bind of all of HOME. A session that names nothing must find no key on any path, and
`git` over SSH must say that the key is missing; one that names `ssh` must reach the
repository through the agent and find no other key. One case mounts something below
HOME in a user namespace, and one looks in a session for the socket of the systemd user
manager, which the machine must have. A case without a desktop reads the texts. Run
it the same way.

`remote_session_e2e::a_session_without_a_host_goes_to_the_machine_with_the_most_room`
gives a server a list of machines (a listener on loopback and a port nobody
listens on) and a small daemon that answers `place`, `bind` and `end`. It checks
where each session runs, what `placement` says, that each lease is tied to a
process of its desktop and given back when none started, that nothing starts when
no machine has room, that a session starts here while the daemon is gone, and that
a server without the list asks nobody.

`tests/paste_verification_e2e.rs` pastes into Chrome.
`a_paste_of_any_size_arrives_whole_and_is_verified_without_a_wait` pastes 100,
10,000 and 100,000 characters of numbered lines at once into a textarea, a
rich-text box and an editor that makes a paragraph of each line, and the page says
whether it holds every line in order. With `verify: false` the call returns
without reading the field.
`a_paste_into_a_long_rich_text_box_is_verified_without_a_wait`
fills an editor with 1,000 paragraphs (about 42,000 characters): pieces of 3,000
characters are verified, and one check asks the application at most three times per
paragraph. In an editor with 21,000
paragraphs the result is unverified and says why, after one read at most. The
counts come from the server's log; the times are printed and are no condition. `KWIN_MCP_E2E_SERVER` runs it against another server.

`remote_session_e2e::a_session_and_its_application_outlive_a_lost_connection`
puts a small proxy between server and listener and cuts it twice, once so that the
listener learns of it and once so that it does not. The session and its window are
the same afterwards, and another server with the same shared secret does not see
them. `KWIN_MCP_TEST_REMOTE_KEEP_SECONDS` shortens the 10 minutes in a debug build.
`a_start_whose_connection_is_lost_leaves_no_desktop` cuts it during a start, and
`a_stop_under_way_is_finished_when_its_caller_comes_back_or_leaves` has a caller come
back and leave, and a local server end, while a desktop of theirs expires. In `a_gap_that_ends_no_connection_is_noticed_and_outlived` the server's only
way is a `pasta` that is stopped, so nothing but the keepalive tells of the gap.
Six more are about a server that is replaced or gives up:
`a_reload_that_fails_keeps_the_sessions`,
`a_goodbye_that_was_taken_back_stays_so_in_any_order`,
`an_older_build_takes_no_session_that_it_could_not_come_back_for`,
`a_client_that_leaves_during_a_reload_takes_its_sessions_along`,
`a_session_that_was_given_up_is_stopped_at_its_listener` and
`a_second_loss_has_a_time_of_its_own`. `KWIN_MCP_TEST_REMOTE_RECONNECT_SECONDS` sets
the time between two dials in a debug build.
`a_signal_during_a_reload_ends_the_server_and_its_desktops` sends SIGTERM at three
places of a reload: twice before the exec and once in the next image, while that waits
for a desktop. The server and its desktops, one here and one on a listener, have to end
each time, and the log says which image ended them. `KWIN_MCP_TEST_RELOAD_PAUSE` names
the place at which a debug build stands still.
`KWIN_MCP_E2E_SERVER` runs the file against another server, and with
`KWIN_MCP_E2E_EVIDENCE` the logs of its servers and listeners stay in that directory.

`remote_session_e2e::a_listener_on_a_network_follows_the_address_of_its_machine`
starts `--listen 10.78.0.0/24` in a network namespace of its own, without an
address first, then with one, then with another. It needs no desktop.

`tests/network_recording_e2e.rs` records a real Chrome with `network_start` and
`network_stop` while a page on a local server goes through every kind of
request (#1026): redirects, 304, memory cache, eight 20 MB responses, POST
bodies, preflight, blocked, refused, cancelled and pending requests, frames,
workers, a popup, a WebSocket, an EventSource and a navigation. The server logs
each request and body, and the capture is compared with that log. Two more cases
open DevTools beside the page, let its own HAR writer export the same page load,
and look up each of its values in the capture, once on the local server and once
on a public site, for which the machine needs the internet. They are run the
same way; `KWIN_MCP_E2E_EVIDENCE` keeps the captures, which hold made-up data and
what the public site sends to a new profile.

`tests/default_profile_cdp_e2e.rs` covers the CDP port on the default profile
of Google Chrome and Microsoft Edge (#948), each case on a synthetic profile in
a private HOME, so no account data is involved: a launch without
`--user-data-dir` (port, `browser_navigate` and scroll reporting through CDP,
and three kinds of second launch that all reach the one running browser),
`--profile-directory`, the profile picker, the host shape the issue came from
(`CHROME_CONFIG_HOME` already set and a launcher flags file that names the data
directory), `cdp: false`, and a stand-in for a Chrome that resolves the linked
default, which the session answers by unlinking it. Two cases navigate a Chrome
without a port through accessibility (#1109): one whose session has 15 % of a
processor, set as `CPUQuota` on its scope, has to land; one that is stopped with
SIGSTOP is given up after 10 s, and at once when it is killed. Two cases open a page as an
`--app` window (#1069): one reads and navigates it through CDP, also after the
time in which an old Chrome opens its update notice (#1079); the other opens
the same page as an `--app` window of a second browser that has no port, and
checks that the page tools refuse that window. It is run the same way. The
Edge case runs when `microsoft-edge-stable` is on PATH or `KWIN_MCP_E2E_EDGE`
names an Edge launcher (an unpacked `.deb`'s `opt/microsoft/msedge/microsoft-edge`
on a path a session sees, such as under `/var/tmp`), and reports itself skipped
otherwise.

`tests/home_overlays_e2e.rs` starts sessions on a made-up HOME with 500 folders and
a mount below one of them (#1094), and counts the session's overlays with and
without root's view of HOME. A user namespace around the server stands in for
root. The server has to be a debug build, which takes another path for the view.
It is run the same way.

`tests/caption_titles_e2e.rs` opens made-up PDFs and pages from 127.0.0.1 whose
titles hold characters that KWin's caption lacks (#1068) or are longer than the
caption (#1072), in a Wayland and in an X11 Chrome window, and checks that
`browser_eval`, `browser_read` and the address bar route of `browser_navigate`
reach the showing tab, and that two windows with one caption are refused. Pages that
answer late or never check the same for a tab that has no title yet, in an app window
and in a German Chrome too. It is run the same way.

`tests/kwin_discovery_e2e.rs` covers `session_start` between KWin's ready
Wayland socket and its input interface (#1067). A stand-in `kwin_wayland` ends,
does not finish starting, does not answer, answers slowly or lacks its input
plugin there, and the installed KWin is stopped or killed at its socket. For a
hung graphics card the stand-in waits in the kernel's graphics code on the real
render nodes, for work that is never submitted: on one of two, where the
installed KWin then starts on the other, and on all of them. The installed KWin
also runs without a renderer, as it does where no render device is usable. A card
that is really lost is not covered: its wait may ignore SIGKILL, and the test of
the check for it reads a made-up sysfs tree. Run it with
`cargo test --test kwin_discovery_e2e -- --ignored`.

`ruby tests/native_paste_e2e.rb /path/to/kwin-mcp /absolute/evidence` exercises
native Ctrl+V and Shift+Insert through a fresh stdio/KWin/Chrome session. It checks
multiline UTF-8 field receipts and independently receives the complete values
through ordinary HTML form POSTs to a local Ruby fixture. It also verifies that
a generated-secret selection returns only protected/unverified paste metadata.
The fixture submits no external form and cleans up its own desktop.

`tests/memory_pressure_e2e.rs` checks that an idle desktop outlives a memory stall
(#1066). A Chrome tab holds hundreds of MiB and a draft; a job outside the session then
takes more RAM than is free, while a watchdog ends every session after 1 s of stall in
2 s. The cases are a host low on RAM, a host with RAM to spare, and one so short of it
that the desktop is frozen. That one comes twice: with a job that starts 45 s after the
last request, and with one that waits until the desktop is in swap. A desktop that is
still being written when the RAM runs out is lost, so the first depends on the speed of
the swap. A last case uses up RAM and swap and checks that one of three desktops is
stopped for it. They refuse to run on a machine with 6 GiB of RAM or more: boot a
virtual machine with 2432 MiB, 4 GiB of swap on a disk of its own, KWin, Chrome, a
compiler and passwordless sudo, and run the test binary there as the user of a systemd
session, with `--test-threads=1`. With the server of 3a7f43a and
`KWIN_MCP_E2E_EXPECT=ended` the first four check that the same job ended the desktop
before. No case covers several servers on one host.

The Rust lifecycle harness and Ruby fixtures use `KWIN_MCP_TEST_TMPDIR`,
then `TMPDIR`, then `/var/tmp` as the fixture parent. The lifecycle harness
creates a unique private HOME there and removes it when the client is dropped.
This keeps nested fixture Unix
socket paths within Linux's pathname limit even in a long checkout path.
Unlike `/tmp`, `/var/tmp` remains visible inside the isolated desktop.

Set `KWIN_MCP_TEST_TMPDIR` to override the fixture HOME parent. Use a short
absolute path outside `/tmp`; nested browser-cache socket fixtures need room
for the generated HOME name and their own subdirectories.

`KWIN_MCP_TEST_TMPDIR` takes precedence over `TMPDIR`, so fixture HOME storage
can be chosen independently of the server's runtime workdir root. The latter
still follows `TMPDIR`. Both overrides must name an existing absolute directory.
The nested-mount fixture uses a short generated name and checks its graphical
socket path against Linux's 107-byte limit with an actionable error.

For example, after building the production binary and lifecycle runner:

```bash
KWIN_MCP_E2E=1 cargo test --test session_lifecycle_e2e \
  session_follows_host_sqlite_wal_rotation -- --ignored --exact --nocapture
```

The desktop cases require the dependencies stated on each ignored test.

The same command works from a checkout whose shell has `NoNewPrivs=1`, such
as a sandboxed worker's: the runner and the server it starts inherit the flag
and the server starts sessions under it. `no_new_privs_e2e.rs` starts the
server through `setpriv --no-new-privs` and inside a `bwrap` user namespace
and checks a window, a screenshot, the session's network and files, and that
`session_stop` leaves no process, scope or directory behind:

```bash
KWIN_MCP_E2E=1 cargo test --test no_new_privs_e2e -- --ignored --test-threads=1
```

## How sessions end (#867, #868, #879, #893, #899, #1150)

`session_end_reports_e2e.rs` starts real desktops and ends them the ways the
reports describe:

```bash
systemd-run --user --quiet --wait --pipe --collect --same-dir -p RuntimeMaxSec=900 \
  --setenv=KWIN_MCP_E2E=1 --setenv=KWIN_MCP_E2E_SERVER=target/release/kwin-mcp \
  <test executable> --ignored --test-threads=1
```

- the sandbox's top process gets SIGTERM from outside: every later call and
  the lifecycle record keep which process ended first, the compositor's exit
  status and the sandbox log tail, and a later server repeats them;
- the server gets SIGTERM while a call runs: the call is answered with
  `server_shutting_down` and the sender (the test's own PID) before the
  transport closes, and a later server names the exited owner, what ended it
  and the recovery;
- the server is killed: its session ends with it and a later server names the
  exited owner;
- the owner re-executes while another server forwards calls to it: the running
  call finishes first and the next one is retried;
- a call is forwarded while the owner refuses it for longer than 8 seconds of a
  re-execution, and arrives; an owner stopped by SIGSTOP takes the connection and
  answers nothing, and the caller is told so within 10 seconds;
- a server re-executes itself (#1150) with a frozen desktop, which it resumes
  before; into an image that finds one frozen; and with a compositor stopped by
  SIGSTOP beside one that runs. The running desktop is served, also for a call that
  another server forwards while the new image still waits; the other is listed
  as `unreachable` with nothing of it removed, also after a second re-execution,
  comes back when its compositor goes on, and can be stopped when it does not;
- the desktop whose clipboard a server filled ends: an update still reaches that
  server (#1127);
- `session_stop` with a stopped compositor, with processes that ignore
  SIGTERM, and with a browser that does not exit (needs Google Chrome) answers
  within its bounds, lists its stages, and leaves nothing of the session
  running.

`session_stop_reports_a_cleanup_that_outlasts_its_limit` needs a debug build
of the server (`KWIN_MCP_E2E_SERVER=target/debug/kwin-mcp`), whose
`KWIN_MCP_TEST_STOP_STORAGE_DELAY_MS` stands in for a disk too busy to delete
the session's files; run it by name. `startup_handshake_e2e.rs` needs no
desktop: it seeds an orphaned workdir with 150,000 files and checks that
`initialize` is answered before the startup sweep has removed them.

## Startup with a stand-in program (#852, #1102, #1108)

```bash
cargo test --test startup_uid_map_e2e -- --ignored --test-threads=1 --nocapture
cargo test --test host_folders_e2e -- --ignored
```

These production-stdio cases run the real server with a stand-in `pasta` or
`bwrap`. They require uinput access and the host's systemd user D-Bus. In two of
them `bwrap` prints the refusal the real one prints where nested user namespaces
are forbidden (`NoNewPrivs` alone no longer causes one), with `XDG_RUNTIME_DIR`
and `DBUS_SESSION_BUS_ADDRESS` unset to exercise the validated host fallback from
#852.

The default mode must return the actual UID-map refusal, structured stderr and
namespace guidance while retaining its workdir. The `--autoclean` mode must
return the same diagnostics after deleting its workdir and disk twin, and keep
the log under `XDG_STATE_HOME` (#1116). The tests independently read the sandbox
log that the error names, ask for the windows of the failed handle, which must
name the same reason, clear that handle, and require successful server exit on
stdin EOF. All fixture files are private
and removed afterward; no desktop is started.

In the other three the stand-in waits while the test removes a folder of
host sockets, the folder of a live database, or a masked socket, as another
program may while a desktop starts, and then runs the real program: the desktop
starts without it, and every other socket of the host's desktop keeps its mask.
Each does so once at `pasta`, before the host's folders are taken, and once at
`bwrap`, after that. Those three need KWin.

`host_folders_e2e.rs` tests the step that takes the folders alone, in a user
namespace with the real bwrap and without a desktop: also for the lower layer of
an overlay, which a session has for each folder of a HOME with mounts below it,
for a folder shared with `host_write_paths`, and for a HOME that is not HOME.

To show the regression against an older binary, set `KWIN_MCP_E2E_SERVER` to its
absolute path. Before the fix of #852, the default case fails because its
response omits the stderr, while the autoclean case passes. Before the step, the
cases with a removed folder or socket fail with what bwrap could not find.

## System Monitor startup and Qt diagnostics

```bash
KWIN_MCP_E2E=1 cargo test --test session_lifecycle_e2e \
  systemmonitor_registers_on_the_private_app_bus_and_qt_failures_reach_stderr \
  -- --ignored --exact --nocapture
```

Requires `plasma-systemmonitor` and the normal KDE session dependencies. The
production stdio test launches System Monitor in a default session,
checks its window through KWin and a screenshot, checks private app service
ownership and wallet access, and requires a Qt platform failure to report its
reason on stderr. It also checks that the app bus differs from the host bus and
that the host system bus still denies name ownership. Set
`KWIN_MCP_TEST_ARTIFACT_DIR` to save RPC evidence and the screenshot. The same
test fails against the pre-fix server supplied with `KWIN_MCP_E2E_SERVER`.

## Saved screenshots and the pointer (#854)

```bash
KWIN_MCP_E2E=1 cargo test --test session_lifecycle_e2e \
  screenshot_can_omit_both_cursor_layers_without_moving_the_pointer -- --ignored --exact --nocapture
```

The production stdio test opens a static Chrome page and independently checks
that a clean crop contains only its background color. It compares saved PNG
bytes for omitted, false, and true `include_cursor` settings across full-window,
region, and cursor crops, and checks agreement with workdir and inline images.
Ordinary captures still show the pointer by default. Set
`KWIN_MCP_E2E_PROOF_DIR` to keep images and metadata, and `KWIN_MCP_E2E_SERVER`
to exercise a pre-fix binary with the same test (it must fail on the saved crop).

## What a session reaches and how its tools name things (#862, #864, #869, #870, #891)

```bash
systemd-run --user --wait --pipe --collect --same-dir --setenv=KWIN_MCP_E2E=1 \
  --setenv=KWIN_MCP_E2E_SERVER=target/release/kwin-mcp \
  target/release/deps/session_one_offs_e2e-<hash> --ignored --test-threads=1 --exact NAME
```

`tests/session_one_offs_e2e.rs` holds one production-stdio case per report; each
fails against a server built before its fix (`KWIN_MCP_E2E_SERVER`):

- `mdns_names`: the host's own `.local` name resolves in a session to the address
  the host gets. Needs avahi-daemon and nss-mdns on the host.
- `absent_host_socket`: a display-attached host process holds
  `~/.local/share/zed/zed-stable.sock`; the session sees no file there, a
  single-instance start (the test executable, run inside the session as
  `session_side_single_instance`) binds its own socket, and the host instance
  receives nothing.
- `session_keyring`: a private bus with an unlocked gnome-keyring stands in for
  the host Secret Service (`KWIN_MCP_SECRET_SERVICE_ADDRESS`). A session started
  with `host_secrets: true` reads the host item with `secret-tool`, stores and
  changes items of its own, and the host keyring is unchanged afterwards; after
  `secret-tool lock` a new session copies nothing, says so, still stores its own
  items, and the host collection is still locked. Needs gnome-keyring-daemon and
  secret-tool.
- `only_the_browser_key_is_copied`: KWallet's own services, gnome-keyring and
  Chrome run on a private bus with a private HOME and hold made-up values. After
  that Chrome signed in to a local site, a session on empty profiles is given
  nothing. One with `host_browser_profile: true` is given the browser's storage
  key and no other item or file of the wallet and the keyring, and its Chrome is
  signed in to the site. One with `host_secrets: true` as well gets the
  items. `only_the_browser_key_is_copied_without_kwalletd` reads the wallet from
  `ksecretd`. A failure names the kind of item, not its value. Needs Xvfb,
  kwalletd6, ksecretd, gnome-keyring-daemon and secret-tool.
- `renamed_element`: Chrome without a debugging port shows a `contenteditable`
  composer named by `aria-label`; the element search finds it by the name as
  typed (`...` for `…`), by `textbox` as well as `entry`, and by the tree's
  `entry <name>` line; after the page renames it, the earlier name still returns
  it with `earlier_name`.
- `concurrent_localhost`: two servers start sessions together, each with a host
  HTTP server on `127.0.0.1`; in each session 100 of 100 `curl
  http://localhost:PORT` requests succeed, Chrome shows the page, a server on
  `::1` only and one started after the session are reached too.

# DevTools placeholder receipt

Run `ruby tests/devtools_placeholder_e2e.rb /path/to/kwin-mcp /path/to/evidence`
on a KDE/KWin host. The fixture starts its own stdio server and isolated fresh
Chrome profile, opens DevTools Network, and locates the Filter field through
accessibility. It checks both the empty placeholder and a genuine `Filter`
value, independently reads each completed value through native copy and the
session clipboard, and saves screenshots and receipts. It closes only its own
session and removes its private HOME.

# Typing receipt diagnostics

Run `ruby tests/typing_receipts_e2e.rb /path/to/kwin-mcp /path/to/evidence`
on a KDE/KWin host. The isolated fresh-Chrome fixture checks a 71-character
address-bar value, the exact 75-character search query from issue 528, a
controlled 72-character limit, a zero-length web field, and a 1,700-character
multiline Markdown value. It independently copies application text through
native Ctrl+A/Ctrl+C and the session clipboard, records phase timings, saves
screenshots, and cleans up its own session.

## Typing focus changes

```bash
ruby tests/typing_focus_e2e.rb /path/to/kwin-mcp /path/to/evidence
```

This production-stdio regression creates fresh Chrome profiles in an owned
session and verifies normal typing by native copy. An application process
already launched inside the session waits for a fixture gate, then opens a
different window or a different tab after the journal confirms eight uppercase
key presses. The tab case requires the KWin window ID to remain unchanged.

Both cases require a partial `target_changed` error, flushed key releases in
the input journal, and correct lowercase typing afterward. Native copies from
both fields record the characters actually observed, including any character
that reached the new field before cancellation. A focused noneditable browser
button must fail preflight with zero key events. The script saves JSON, input
journal and screenshots, then stops its session and removes its private HOME
and temp root. Chrome and the ordinary desktop dependencies are required.

## Typing and paste targets

`tests/typing_targets_e2e.rs` has six ignored cases.
`a_paste_into_konsole_reports_what_it_did_however_late` stops Konsole alone for 1.5
seconds in the middle of a paste (#1111): plain text, a control character and 9,000
characters each give the same result as without the stop.
`a_paste_into_xterm_arrives_and_stays_unverified` pastes into an X11 window. One types into an `--app`
window, which is refused without a focused field like any browser window (#1088);
one gives an Electron app that calls itself Chrome the CDP port, and checks that the
page tools refuse it and that it takes keys like any application (#1089). The Chrome case types into
a number input, the in-page search bar and the DevTools console prompt, repeats
the first two after DevTools was opened and closed, checks that a read-only
input is refused by name and that a 360,000-character field is typed into and
reported `unverified`. The Konsole case pastes a command right after
`launch_app`, runs it and reads the file it writes, then pastes a control
character and expects the confirmation dialog in the result.
`KWIN_MCP_E2E_SERVER` selects the server binary and `KWIN_MCP_E2E_EVIDENCE` a
directory for screenshots. Chrome names a window's frame after the search bar
only some of the time, so that binding is covered by the unit test
`a_frame_renamed_by_its_application_is_bound_through_its_process` on a stand-in
accessibility bus.

## File chooser capture identity

```bash
ruby tests/transient_chooser_e2e.rb /path/to/kwin-mcp /path/to/evidence candidate
```

This production-stdio test opens an owned fresh Chrome window and its native
file chooser. It requires a successful pixel-verified chooser image, then
closes the chooser during a pending capture and requires an explicit
`transient_capture_unverified` error without an image. It also checks the
restored parent and a region extending outside the window. `baseline` mode
records the older misleading capture for comparison. The script saves RPC
evidence and PNGs, stops its session, and removes its private HOME and temp
root. Chrome and the normal session dependencies are required.

The checked-in `evidence/396` images show the baseline race returning parent
pixels under the chooser's identity, and the candidate's verified chooser and
subsequent parent capture. The candidate rejects the race, so that response
intentionally has no PNG.

## A dialog's own dropdown (#983)

```bash
systemd-run --user --quiet --wait --pipe --collect --same-dir -p RuntimeMaxSec=600 \
  --setenv=KWIN_MCP_E2E_SERVER=target/debug/kwin-mcp \
  target/debug/deps/dialog_popup_capture_e2e-<hash> --ignored --test-threads=1
```

`tests/dialog_popup_capture_e2e.rs` builds `tests/fixtures/dialog_dropdown.c`
with cc and GTK 3 into the session's workdir: a main window and a dialog
transient for it whose button or combo box opens a magenta dropdown.
`KWIN_MCP_E2E_EVIDENCE=<directory>` keeps the replies and images.

- `a_wx_style_dropdown_over_an_x11_dialog_is_in_its_screenshot`: under X11 the
  dropdown is an override-redirect window with no type hint, the way wxWidgets
  makes one (Bambu Studio, the report), and `window_list` shows only the two
  windows. The screenshot is pixel-verified, reports the dropdown as an
  unlisted popup at the rectangle the fixture wrote, shows it magenta, and a
  region equal to that rectangle shows all of it, including the part below the
  dialog; a cursor crop is not refused either.
- `a_combo_menu_over_a_wayland_dialog_is_in_its_screenshot`: a combo box's
  menu, an xdg_popup that `window_list` lists as a popup transient for the
  dialog, is reported with its ID and region and shown in the image.
- `another_programs_window_over_the_dialog_is_still_refused`: a second process
  maps an override-redirect window over the dialog, and the screenshot is still
  refused with `transient_capture_unverified`.

Against a server built before the fix the first two fail with the report's
`transient_capture_unverified`; the third passes on both.

# Remote viewer stream

```bash
cargo test --release --test remote_viewer_e2e -- --ignored --test-threads 1 \
  a_remote_session a_reexecution raw_frames every_way a_window_the_compositor \
  the_remote_viewer_bridges
cargo test --release --test remote_viewer_e2e -- --ignored two_viewers --nocapture
cargo test --release --test remote_viewer_e2e -- --ignored measure_the_stream --nocapture
```

Each test starts production servers from one private HOME that holds a shared
secret: a listener on a loopback port, the server that starts sessions on it,
and a third server whose isolated desktop receives the viewer windows, so
nothing opens on the tester's own desktop. `--link-mbps` on the listener makes
the loopback socket behave like a link of that speed. The tests read each
viewer's `viewer-stream.json` counters and logs. Build in release: the
software DSC codec is too slow unoptimized for the viewer's start timeout. Do
not edit `src/` or rebuild while they run: a server started from `target/`
rebuilds and re-executes itself when its sources change, in the middle of a
test's measurements, and the listener, which does not re-execute, would keep
running the old build.

- `a_remote_session_streams_changed_frames_to_a_viewer_on_the_callers_machine`
  (20 Mb/s link): a 1280x720 window gets DSC at the 6 bpp the link carries and,
  once the screen is still, the same frame as exact pixels; a 320x180 window
  gets raw frames; an idle screen sends none; agent typing sends some; keys
  typed into the window create a file in the session; `screenshot` still
  returns 1280x720; the sender stops when the viewer is killed, on
  `viewer_close`, and when the calling server is killed.
- `raw_frames_show_the_sessions_exact_pixels_and_a_still_dsc_frame_becomes_exact`:
  Gwenview shows a picture with every value of each channel in a 1280x720
  session, and the viewer window has the same size. The session's own
  `screenshot`, the frame the viewer received (written through
  `KWIN_VIEWER_STREAM_DUMP`) and a screenshot of the viewer's window on its
  desktop are compared pixel for pixel, over an unlimited link (raw) and over
  a 20 Mb/s link (DSC, then the settled exact frame). A 64x64 corner where the
  pointer is parked is left out, because the stream draws the pointer and a
  screenshot with `include_cursor=false` does not.
- `a_remote_session_and_its_viewer_survive_the_callers_reexecution` (#926): the
  calling server runs a private copy of the binary, and a new modification
  time on it makes the server re-execute itself, twice. Each time the listener
  logs no disconnect, the sandbox, the frame sender and the viewer keep their
  PIDs, the viewer is still the server's child, `session_list` shows the
  session with its host, `window_list` and `screenshot` answer on the same
  ID, typed text reaches the window as new presented frames, and
  `viewer_open` reports `already_open`, and no socket of the server is
  inheritable by its children. `session_stop` then ends all of it, and
  killing the server with a second session open makes the listener log the
  disconnect within 5 seconds and stop that session.
  `KWIN_MCP_TEST_EVIDENCE=DIR` keeps the window's and the session's
  screenshots after each re-execution and both logs; `evidence/926` holds one
  run's.
- `a_reexecution_into_a_binary_without_the_handover_closes_the_connection`:
  the server's binary is replaced by the same build with one byte of
  `remote::ADOPTS_CONTROL_MARK` and one of `remote::COMES_BACK_MARK` changed,
  which the running server takes for a build from before both. It re-executes without them:
  the listener logs the disconnect within 5 seconds and stops the session,
  `session_list` shows it as `connection_lost` with its host, and
  `session_stop` clears it.
- `every_way_a_stream_ends_leaves_nothing_running`: the sender killed, the
  viewer killed, the window closed, `viewer_close`, `session_stop`, and the
  listener killed each end both processes; a viewer stopped for six seconds
  holds its sender back without growing it and then resumes.
- `two_viewers_stay_stable_through_minutes_of_changes_resizes_and_mode_switches`
  (soak, four minutes; `KWIN_MCP_SOAK_SECONDS` changes that): two sessions and
  two viewers over a 40 Mb/s link, text scrolling in both, a resize every 15
  seconds that changes the mode, one stalled viewer. It asserts frames in
  every 5 second interval, no frame-socket or picture error in any log, mode
  switches and settles counted, no growth of sender or viewer memory between
  the halves of the run, and no viewer or sender process afterwards.
- `measure_the_stream_under_scrolling_text` prints, for each session height in
  `KWIN_MCP_STREAM_HEIGHTS` (default `1080,720`) and link speed in
  `KWIN_MCP_STREAM_LINKS` (default `1000,500,200,100`; `0` is unlimited), the
  chosen mode, bytes per frame, frames per second, capture-to-present latency,
  processor use of sender and viewer, and what the still frame became.
  `KWIN_MCP_TEST_BINARY` names another kwin-mcp build to measure.
- `a_window_the_compositor_does_not_show_still_presents_the_frames_it_receives`:
  the viewer window is minimized while text scrolls. It gets no frame
  callbacks then, and must go on presenting what arrives (`presented` in its
  counters keeps up with `frames`, counted as `presented_unshown`), return to
  the compositor's redraws when it is shown again, and close when its stream
  ends while it is minimized.
- `a_window_that_waited_for_its_first_picture_is_drawn_when_the_compositor_asks`:
  the frame sender is stopped until the window has waited 300 ms for its first
  picture. The viewer must not take that time for a compositor that asks for
  nothing: `presented_unshown` stays 0, for five viewers one after another.
- `the_local_viewer_keeps_showing_a_changing_session`: the local viewer, which
  shares the window code, shows different pictures over time.
- `the_remote_viewer_bridges_the_callers_clipboard_and_gives_the_agent_its_selection_back`
  (needs KWrite): the isolated desktop that receives the windows stands for the
  caller's machine, so its clipboard is the caller's and the tester's own is
  never touched. Ctrl+V and Shift+Insert in the window paste that clipboard
  into a document in the remote session (read back from the file the session
  saves), Ctrl+C and Ctrl+X put the session's selection on it, and the agent's
  selection is back in the session after each. `clipboard_write target=host`
  on the remote session writes the caller's clipboard, and a generated secret
  reaches the session only through the viewer paste and is in no result and
  no log. A second session with its own viewer sees none of it. With
  `KWIN_MCP_TEST_EVIDENCE=DIR` it keeps screenshots of the window.

Every test that streams also checks that the window presents: frames that
arrive while `presented` stands still fail it.

What the isolated desktop cannot show is the tester's own: real outputs with
their scale and HDR mode, and the states in which that compositor repaints
nothing (outputs powered off, a locked screen). One test opens its window
there, for six seconds per session size:

```bash
KWIN_MCP_STREAM_HEIGHTS=1080,1350 KWIN_MCP_STREAM_EVIDENCE=/some/directory \
  cargo test --release --test remote_viewer_e2e -- --ignored the_viewer_presents --nocapture
```

`the_viewer_presents_the_frames_it_receives_on_the_testers_own_desktop` fails
when a second with frames has almost no presents, and with
`KWIN_MCP_STREAM_EVIDENCE` it copies the viewer's log and takes two screenshots
of the window (kdotool makes it the active window, spectacle captures it),
which must differ. `KWIN_MCP_REAL_DESKTOP_MOVE=X,Y` moves the window first, to
choose the output. Run it once with the screens on and once with them off
(`kscreen-doctor --dpms off`): the log says which presents the compositor did
not ask for. A 1920x1080 session on an output at scale 1.25 gives a window of
2400x1350 device pixels, larger than the session; a 2400x1350 session there is
shown one to one.

## Viewer target and session end

`tests/viewer_target_e2e.rs` covers the viewer's link to its session (#911)
and `session_stop`'s report of processes that are still exiting (#922).
`viewer_close_succeeds_for_a_session_whose_owner_is_gone` needs no desktop.
The others start real isolated desktops and open every viewer window inside
one of them:

```bash
KWIN_MCP_E2E=1 cargo test --release --test viewer_target_e2e -- --ignored --test-threads=1
```

`the_viewer_names_a_screencast_node_that_is_in_another_pipewire_daemon` starts
two private PipeWire daemons with their own WirePlumber and a bare
`kwin_wayland --virtual`, so it needs `pipewire`, `wireplumber` and
`dbus-run-session` on PATH. `a_confined_server_links_no_host_socket_and_its_viewer_opens`
runs the server under `unshare --user --map-current-user`, which needs
unprivileged user namespaces.
`a_clipboard_write_reaches_a_desktop_that_was_started_again` gives two desktops the
same name, one after the other (#1127), and
`a_viewer_opens_although_the_clipboard_cannot_be_filled` stops the compositor of the
desktop until the server has given its clipboard up.
