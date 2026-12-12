#!/usr/bin/env python3
import os
import signal

from pexpect_helper import SpawnedProc, get_prompt_re

sp = SpawnedProc()
send, sendline, sleep, expect_prompt, expect_re, expect_str = (
    sp.send,
    sp.sendline,
    sp.sleep,
    sp.expect_prompt,
    sp.expect_re,
    sp.expect_str,
)
expect_prompt()

# A background task that reads the terminal is stopped at the read: it creates no suspension
# handle and does not consume the session's input.
sendline("begin; read -l line; echo got=$line; end &")
expect_prompt()
sleep(0.2)
sendline("jobs; echo jobs_done")
expect_prompt("jobs_done")
sendline("echo separate")
expect_prompt("separate")

# Foregrounding the job lets the read consume the terminal input.
sendline("fg %1")
sleep(0.2)
send("typed\n")
expect_prompt("got=typed")
sendline("jobs")
expect_prompt("There are no jobs")

# A task whose descriptor 0 is a file reads it without a terminal stop.
sendline("begin; read -l line; echo read=$line; end < /dev/null &")
expect_prompt("read=")

# The login-shell rule refuses to suspend an interactive login shell; --force stops the shell
# process, which SIGCONT resumes.
login = SpawnedProc(args=["--login"])
login.expect_prompt()
login.sendline("suspend")
login.expect_prompt("Refusing to suspend interactive login shell")
login.sendline("suspend --force")
# The stopped shell returns no prompt.
login.expect_re(get_prompt_re(3), shouldfail=True, timeout=0.5)
os.kill(login.spawn.pid, signal.SIGCONT)
login.expect_prompt()

# Two background tasks at their terminal reads stop as a job-control state: the job listing reports
# the stopped class for both, and a wait on the job does not await it. Foregrounding one of them
# releases only that read; the other stays stopped.
follow = SpawnedProc()
follow.expect_prompt()
follow.sendline("begin; read -l line; echo gotA=$line; end &")
follow.expect_prompt()
follow.sendline("begin; builtin read -l line; echo gotB=$line; end &")
follow.expect_prompt()
# A blocking command lets the scheduler run the two tasks to their terminal reads.
follow.sendline("sleep 0.1")
follow.expect_prompt()
follow.sendline("jobs")
follow.expect_prompt("suspended")
assert "gotA=$line" in follow.spawn.before
assert "gotB=$line" in follow.spawn.before

follow.sendline("wait %2; echo suspended_status=[$status]")
follow.expect_prompt("suspended_status=\\[0\\]")

# Continuing the stopped job wakes its read; the job is still not foreground, so the read stops
# again.
follow.sendline("bg %2")
follow.expect_prompt()
follow.sendline("sleep 0.1")
follow.expect_prompt()
follow.sendline("jobs")
follow.expect_prompt("suspended")
assert "gotB=$line" in follow.spawn.before

# Foregrounding the plain read releases it and consumes the terminal input.
follow.sendline("fg %1")
follow.sleep(0.2)
follow.send("alpha\n")
follow.expect_prompt("gotA=alpha")

# The other task is still stopped at its read, and foregrounding it consumes the next input.
follow.sendline("jobs")
follow.expect_prompt("suspended")
follow.sendline("fg %2")
follow.sleep(0.2)
follow.send("beta\n")
follow.expect_prompt("gotB=beta")
follow.sendline("jobs")
follow.expect_prompt("There are no jobs")

# A stop signal reaches the task job's closure: the job reports suspended, and foregrounding it
# resumes the evaluation to completion.
stopped = SpawnedProc()
stopped.expect_prompt()
stopped.sendline("begin; sleep 0.2; echo stop_done; end &")
stopped.expect_prompt()
stopped.sendline("sleep 0.05")
stopped.expect_prompt()
stopped.sendline("kill -STOP %1")
stopped.expect_prompt()
stopped.sendline("sleep 0.1")
stopped.expect_prompt()
stopped.sendline("jobs")
stopped.expect_prompt("suspended")
stopped.sendline("fg %1")
stopped.expect_prompt("stop_done")

# A detached continuation that reads its terminal descriptor is a background process group's read:
# its attempt to take the terminal is refused, so it stops before printing a prompt or consuming any
# of the session's input, and SIGCONT retries it into the same stop. Its process group is its own and
# is not the terminal's foreground group, which stays the shell's.
dread = SpawnedProc()
dread.expect_prompt()
dread.sendline("set -g dread_dir (mktemp -d)")
dread.expect_prompt()
dread.sendline(
    "begin; suspend > $dread_dir/handle;"
    " ps -o tpgid= -p $fish_pid > $dread_dir/tpgid;"
    " ps -o pgid= -p $fish_pid > $dread_dir/pgid;"
    " read -l line; echo got=$line; end &"
)
dread.expect_prompt()
dread.sleep(0.2)
dread.sendline(
    "disown (cat $dread_dir/handle) 2>/dev/null;"
    " set -g dread_pid $last_pid; echo dread_pid=$dread_pid"
)
detached_pid = int(dread.expect_re(r"dread_pid=(\d+)").group(1))
dread.expect_prompt()
dread.sendline("set -g dread_shell_pgid (string trim -- (ps -o pgid= -p $fish_pid))")
dread.expect_prompt()
# The child has written both process facts and is stopped at its terminal read.
dread.sleep(0.2)
dread.sendline(
    'echo "groups=[$(string trim -- $(cat $dread_dir/pgid))]'
    '[$(string trim -- $(cat $dread_dir/tpgid))][$dread_shell_pgid]"'
)
groups = dread.expect_re(r"groups=\[(\d+)\]\[(-?\d+)\]\[(\d+)\]")
dread.expect_prompt()
child_pgid, child_tpgid, shell_pgid = (int(g) for g in groups.groups())
assert child_pgid == detached_pid
assert child_tpgid == shell_pgid
assert child_tpgid != detached_pid
dread.sendline("echo stat=(string trim -- (ps -o stat= -p $dread_pid))")
dread.expect_prompt(r"stat=T")
# The stopped read consumes no input: the shell runs the next command normally.
dread.sendline("echo separate")
dread.expect_prompt("separate")
assert "got=" not in dread.spawn.before
dread.sendline("echo stat_again=(string trim -- (ps -o stat= -p $dread_pid))")
dread.expect_prompt(r"stat_again=T")
# Continuing the process retries the read, which stops again: it is still not foreground.
dread.sendline("kill -CONT $dread_pid")
dread.expect_prompt()
dread.sleep(0.1)
dread.sendline("echo stat_after=(string trim -- (ps -o stat= -p $dread_pid))")
dread.expect_prompt(r"stat_after=T")
# A stopped process does not run a termination handler: kill it while it is stopped.
dread.sendline("kill -KILL $dread_pid")
dread.expect_prompt()

