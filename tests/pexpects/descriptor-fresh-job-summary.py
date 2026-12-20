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

    sendline("function fish_job_summary; echo summary-out; echo summary-err >&2; echo summary-fd3 >&3; end")
    expect_prompt()

    # A block suppresses ordinary job summaries, but a crash signal still emits
    # one while the block's fd 3 binding is active. The job signals itself after
    # writing the terminal marker, avoiding a sleep or external killer; the
    # summary sees shell standards and the block's explicit fd 3.
    sendline(
        f"begin; command sh -c 'echo started >&4; kill -ILL $$'; echo done; end "
        f"4>&1 >{directory}/out 2>{directory}/err 3>{directory}/fd3"
    )
    expect_re(r"\r\nstarted\r\n")
    expect_str("summary-out")
    expect_str("summary-err")
    expect_prompt()

    sendline(f"echo out=(string join , -- (command cat {directory}/out))")
    expect_prompt(r"out=done")
    sendline(f"echo fd3=(string join , -- (command cat {directory}/fd3))")
    expect_prompt(r"fd3=summary-fd3")
    sendline(
        f"echo err_summary=(string match -q -- summary-err (command cat {directory}/err); echo $status)"
    )
    expect_prompt(r"err_summary=1")
