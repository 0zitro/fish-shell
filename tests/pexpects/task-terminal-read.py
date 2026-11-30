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
