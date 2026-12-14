#!/usr/bin/env python3
import os
import shutil
import tempfile

from pexpect_helper import SpawnedProc

sp = SpawnedProc(timeout=10)
send, sendline, sleep, expect_prompt, expect_re, expect_str = (
    sp.send,
    sp.sendline,
    sp.sleep,
    sp.expect_prompt,
    sp.expect_re,
    sp.expect_str,
)
expect_prompt()

report_dir = tempfile.mkdtemp()
handle_file = os.path.join(report_dir, "handle")
command_line_file = os.path.join(report_dir, "command_line")

# A detached continuation owns its reader state: the shell's reading context and its command line are
# not reachable from the process the detachment creates. The child reports the command line it sees;
# without the fork boundary's child-state reset it was the shell's line, the one being executed.
sendline(
    "begin; suspend > "
    + handle_file
    + "; commandline -b > "
    + command_line_file
    + "; end &"
)
expect_prompt()
# A wait without operands returns when the running task job reaches its suspension point.
sendline("wait")
expect_prompt()
sendline(f"disown (cat {handle_file})")
expect_prompt()

# The detached process's completion is the shell's join, after its report is written.
sendline("builtin wait $last_pid 2>/dev/null")
expect_prompt()
sendline(f"test -s {command_line_file}; or echo command_line_empty=0")
expect_prompt("command_line_empty=0")

shutil.rmtree(report_dir)
send("\x04")  # <c-d>
expect_str("")
