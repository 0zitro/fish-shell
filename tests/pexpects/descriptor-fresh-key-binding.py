#!/usr/bin/env python3
from pexpect_helper import SpawnedProc
import tempfile

sp = SpawnedProc()
send, sendline, expect_prompt, expect_re, expect_str = (
    sp.send,
    sp.sendline,
    sp.expect_prompt,
    sp.expect_re,
    sp.expect_str,
)

with tempfile.TemporaryDirectory() as directory:
    expect_prompt()

    sendline("bind ctrl-o 'echo bound-out; echo bound-err >&2; echo bound-fd3 >&3'")
    expect_prompt()

    # The block redirects stdout, stderr and fd 3, while keeping fd 4 on the
    # terminal so the test knows the read is waiting. The key-binding command is
    # a fresh execution: its standards are the shell's, while fd 3 is the block's
    # explicit binding.
    sendline(
        f"begin; echo ready >&4; read -l line; echo got=$line; end "
        f"4>&1 >{directory}/out 2>{directory}/err 3>{directory}/fd3"
    )
    expect_re(r"\r\nready\r\n")
    send("\017")
    expect_str("bound-out")
    expect_str("bound-err")
    sendline("typed")
    expect_prompt()

    sendline(f"echo out=(string join , -- (command cat {directory}/out))")
    expect_prompt(r"out=got=typed")
    sendline(f"echo fd3=(string join , -- (command cat {directory}/fd3))")
    expect_prompt(r"fd3=bound-fd3")
    sendline(
        f"echo err_stdout=(string match -q -- bound-out (command cat {directory}/err); echo $status)"
    )
    expect_prompt(r"err_stdout=1")
    sendline(
        f"echo err_stderr=(string match -q -- bound-err (command cat {directory}/err); echo $status)"
    )
    expect_prompt(r"err_stderr=1")
