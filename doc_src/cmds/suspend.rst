suspend - suspend the current shell or a stream
===============================================

Synopsis
--------

.. synopsis::

    suspend [--force]
    suspend [--fd FD] ... SOURCE ...
    ... | suspend

Description
-----------

``suspend`` suspends execution of the current shell by sending it a SIGTSTP signal, returning to the controlling process. It can be resumed later by sending it a SIGCONT.  In order to prevent suspending a shell that doesn't have a controlling process, it will not suspend the shell if it is a login shell. This requirement is bypassed if the **--force** option is given or the shell is not interactive.

When the standard input is directly redirected, ``suspend`` records the shell's end of that input instead and writes a suspension handle of the form ``^N`` to its standard output.
The command itself does not block: the pipeline that feeds the input keeps running in the background, and a later :doc:`resume <resume>` waits for the stream and passes it on.
A stage after ``suspend`` receives the handle like any other output of the command.

With operands, the **command form** starts the operands as one pipeline.
The operands are joined with spaces into one source string, as the operands of ``eval`` are, and must contain one pipeline.
The pipeline runs as one job with its standard descriptors suspended:

- descriptor 0 of the first stage reads a pipe whose write end the shell records;
- descriptor 1 of the last stage writes a pipe whose read end the shell records;
- descriptor 2 of every stage writes one pipe whose read end the shell records.

``--fd FD[:DIRECTION][=BACKEND]`` suspends one more descriptor of the pipeline.
The direction and the backend are separately optional; an omitted direction takes the backend's default.
The default backend is a pipe: ``--fd FD`` makes the pipeline write ``FD`` and records the read end, while ``--fd FD:in`` makes the pipeline read ``FD`` and records the write end.
A pipe does not accept ``inout``.

``--fd FD[:in|out|inout]=pty`` creates a pseudo-terminal pair.
The source descriptor is the slave and the recorded endpoint is the master; the direction is ``inout`` and no other direction is accepted.

``--fd FD[:in|out|inout]=socketpair`` creates a Unix socket pair.
The source descriptor is one endpoint and the recorded endpoint is the other; the direction is ``inout`` and no other direction is accepted.

``--fd FD[:in|out|inout]=pair:S:D`` uses two connected descriptors supplied by the caller.
``S`` and ``D`` stand for distinct, open descriptor numbers above 2; the source descriptor is the descriptor ``S`` names, and the recorded endpoint is the descriptor ``D`` names.
The binding takes ownership of both.
The direction defaults to ``inout``; any direction is accepted because the caller controls the connection.

``--fd FD[:in|out|inout]=inherit:PATH`` opens ``PATH`` for the source descriptor and records no endpoint.
The direction selects the open mode: ``in`` is read-only, ``out`` is write-only, and ``inout``, the default, is read-write.
Every stage that uses a bound descriptor number sees that one descriptor.
A recorded ``inout`` endpoint is connected by :doc:`resume <resume>` to the resuming command's standard input and standard output: standard input is copied to the recorded endpoint, and the endpoint's output is relayed to standard output.
When the resuming command's standard input is also the source of descriptor 0, both the descriptor 0 record and every ``inout`` record receive the same bytes.
End of input half-closes a socket endpoint; a pseudo-terminal receives the end-of-file character because it has no half-close, and its output side stays open.

``--fd FD[:in|out|inout]=recorded:HANDLE[:SOURCE_FD]`` adopts a descriptor recorded by an earlier command-form suspension.
``HANDLE`` names that suspension and ``SOURCE_FD`` selects the descriptor recorded into it, defaulting to the target ``FD``.
The selected entry must be a recorded endpoint, not a captured output, and the source must be a command-form suspension; a stream suspension's producer job and a task suspension's retained evaluation are not descriptor sources.
``SOURCE_FD`` is a descriptor number in the source evaluation, so a recorded standard descriptor of the source is selectable, while the target ``FD`` keeps the rule above 2.
The recorded shell end is moved into the new task as an inherited descriptor and no peer is recorded for it.
The source record keeps its other descriptors, its handle and its job link.
The target direction is the dual of the recorded direction: an omitted direction is derived from that entry and an explicit direction must match it.

The handle is written to the standard output of ``suspend``; a redirection on the ``suspend`` command applies to the handle, not to the started pipeline.

A source stage that the shell evaluates itself, such as a builtin or a function, is not launched as a background job.
The command blocks while that evaluation runs, and an interrupt cancels it before a handle is written.

A redirection on the ``suspend`` stage selects where the handle is written.

Example
-------

::

    > echo 1 | cat --show-all | suspend
    ^1
    > resume ^1
    1$

    > set -l h (suspend --fd 5 'echo one >&5 | echo two >&5')
    > resume $h 5>| command sort
    one
    two

    > set -l pair (suspend --fd 3=socketpair 'sh -c "echo hello >&3"')
    > set -l reader (suspend --fd 3=recorded:$pair 'sh -c "cat <&3"')
    > resume $reader
    hello
