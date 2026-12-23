# brush (LeandrOS port)

Upstream: <https://github.com/reubeno/brush>, MIT. The bash-compatible shell
that is the login shell for every account (`/bin/brush`, hardlinked as
`/bin/sh`).

Pinned upstream commit `e46b4ae` (`build(deps): bump the github-actions group
with 9 updates (#1238)`, 2026-09). The LeandrOS deltas are the patches in
`patches/`, applied in name order on top of that commit; they are the
commits of the `leandros` branch of the sibling checkout, produced with
`git format-patch e46b4ae..leandros`.

## Where it is built from

Unlike the ports with a `build.sh`, brush is not fetched into a `.work`
tree: `scripts/build-all.sh` (`build_brush`) builds the **sibling checkout**
`../brush` (`~/code/brush` on the Mac, `leandros-siblings/brush` on the
Linux boxes) with the repo's pinned nightly for both musl targets, and
`scripts/mkfs-f2fs-populated.py` packs `../brush/target/<triple>/release/brush`.
That checkout must be upstream `e46b4ae` plus exactly these patches.
`sync.sh check` verifies that (tree clean, HEAD's diff against the pin equals
the patches); `sync.sh apply` resets a checkout to the pin and applies them.
`build_brush` runs `sync.sh check` once per build and stops on a mismatch
(`LEANDROS_BRUSH_UNCHECKED=1` builds an off-pin tree anyway, for local brush
work): the Mac checkout once lagged without patch 0003, so only the aarch64
images had a `/bin/sh` whose `cmd & exec other` could drop `cmd` (PipeWire
missing from COSMIC sessions, lane pwrace 2026-10-02).

brush also needs the sibling `../crossterm` (the 0.29.0 fork with the CPR
desync fix, 2 commits: unmodified import + fix); patch 0001 wires it in
through `[patch.crates-io]`. A missing `../crossterm` fails the build
outright.

## The LeandrOS deltas

`0001-LeandrOS-integration-…`: the `[patch.crates-io] crossterm` line, the
`kill` builtin fixes (default SIGTERM, numeric `-s N`, `kill -0` probes with
signal 0 — `dbus-run-session` relies on it) and the first version of the
background-job pid slot.

`0002-interp-yield-cooperatively-…`: `consume_budget()` at the top of every
loop iteration so N builtin-only background loops cannot occupy all N tokio
workers and freeze the shell.

`0003-jobs-continue-and-signal-whole-process-groups-…` (lane/brush,
2026-09-18): the three job-control bugs from the former work tracker's "Open work":

* `fg`/`bg`/`kill %n` sent their signal to one pid; a stopped pipeline has
  every member stopped, so `fg` continued the leader only, then waited on
  the still-stopped members for ever with the terminal handed to the job:
  the login shell hung. Signals now go to the job's process group
  (`killpg`) when it has one, per pid otherwise (job control off).
* A pipeline failing after a member took the terminal propagated the error
  without giving the terminal back (bash: `give_terminal_to(shell_pgrp)` on
  every path). `Pipeline::execute` and `fg` restore the shell's group on
  every path.
* `cmd &` printed `[1] <pid unknown>`: the parent now waits for the
  background task to decide its first command (first process spawned, a
  loop entered, or the task done) before announcing, so `[n] pid` and `$!`
  are real immediately. The slot also carries the pgid.

All three reproduce on Linux too: `cargo test -p brush-shell --test
brush-interactive-tests` gains `run_pipeline_suspend_and_fg` and
`run_in_background_reports_pid` (both fail on `e46b4ae`+0001+0002), and
`tests/cases/compat/background_jobs.yaml` gains `$!` cases compared against
bash. The guest-side regression is `scripts/shjobs.py` (serial console: ^Z,
`fg`, `bg`, `jobs`, `kill %1`, `cmd &`, pipelines whose members exit in
either order, spawn/redirect failures mid-pipeline, ^C — the shell must
still execute a typed command after every case).

`0004-openfiles-dup-the-shell-s-stdio-…`: `TryFrom<OpenFile> for Stdio` duplicated
nothing for Stdin/Stdout/Stderr and used `Stdio::inherit()`, which gave the
child its own slot's stream. With the shell's stderr or stdout redirected,
`cmd >&2` and `cmd 2>&1` sent output to the wrong place. The descriptor is now
duplicated with `try_clone_to_owned`.

`0005-commands-chdir-a-child-only-when-…`: brush tracks its working directory
without moving the process and had every child `chdir()` into it, which needs
search permission the inherited directory may not grant. `su leandro -c cmd`
from root's 0700 `/root` (where an SSH root login lands) made every command
fail with EACCES; bash just runs the child in the inherited directory. The
child now changes directory only when the process is not already there.

`0006-export-assign-and-export-NAME-value-words-…`: `export` also assigns a
`NAME=value` word that came out of an expansion.

`0007-interp-run-a-pipeline-element-with-a-shell-of-its-ow…`: a compound command
or function in a pipeline runs in a blocking task of its own, so the next command
is spawned while it runs; a broken pipe ends it with status 141.

`0007-interactive-a-late-cursor-position-reply-…`: before each prompt the
line editor asks the terminal for the cursor position and crossterm gives up
after 10 s. A terminal emulator still starting up on a loaded machine (first
login, emulated aarch64) answers later than that; brush then ended, and
cosmic-term closed with it. The query is repeated instead. A closed terminal
still ends the shell (EOF/EIO).

`0007-interp-run-a-pipeline-element-…`: an element of a pipeline that has a
shell of its own (a group, a loop, a function, a builtin) runs beside the
others instead of before them, so a part that fills its pipe no longer hangs
the shell. These parts were tasks inside the shell; 0008 changes that where
there is job control.

`0008-jobs-run-the-shell-s-own-pipeline-parts-…`: with job control, a group,
loop or function in a pipeline, and `read`, `mapfile` and `source`, are
processes in the pipeline's process group, so ^Z, `fg`, `bg` and ^C work on
them. fork() is not safe in a process with threads, so the shell starts itself
again (`/proc/self/exe --job-part <fd>`) and sends its state and the syntax
tree through a pipe (`brush-core/src/jobpart.rs`, feature `job-parts`).
Scripts, command substitutions and `&` lists keep the tasks. When a job stops,
a task that is left (`echo x | ...`) joins the stopped job instead of being
waited for. Tests: `suspend_and_fg_pipeline_parts_run_by_the_shell` and
`scripts/shjobs.py`.

## Known limits (upstream architecture, not regressions)

* A background job whose first command is a builtin, a function body that
  spawns nothing, or a loop has no pid: brush runs it as an in-process task
  (bash forks a subshell). `$!` is empty and `kill %n` fails for such jobs.
* `( ... )` that is not part of a pipeline runs inside the shell: ^Z reaches
  only the program running in it.
* `jobs` lists a job killed while stopped as `Stopped` until the next
  prompt reaps it (`Done`); `wait` returns immediately, so nothing is stuck.
* `wait <pid>` is not implemented (`wait` without arguments is).
