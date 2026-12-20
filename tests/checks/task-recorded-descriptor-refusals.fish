# RUN: %fish %s

# A refused binding must leave the source record for its next consumer: the record's entries,
# handle and job still belong to the source evaluation. The same record therefore supplies a valid
# reader after every refusal in this block.
set -l source (suspend --fd 3=socketpair 'sh -c "echo ok >&3"')

# A named source fd must exist in the source map; a missing entry has no endpoint to move.
suspend --fd 4=recorded:$source:9 'true' 2>/dev/null
echo missing=$status
# CHECK: missing=2

# A capture is an element buffer, not a channel endpoint, so it cannot be adopted.
suspend --fd 4=recorded:$source:1 'true' 2>/dev/null
echo capture=$status
# CHECK: capture=2

# The source direction belongs to the source evaluation; an explicit target direction is accepted
# only when it is the dual of that side.
suspend --fd 4:in=recorded:$source:3 'true' 2>/dev/null
echo direction=$status
# CHECK: direction=2

# One recorded entry can be moved once; two targets may not claim the same endpoint.
suspend --fd 4=recorded:$source:3 --fd 5=recorded:$source:3 'true' 2>/dev/null
echo duplicate_source=$status
# CHECK: duplicate_source=2

# A malformed source descriptor is refused before the record is consulted.
suspend --fd 4=recorded:$source:nope 'true' 2>/dev/null
echo invalid_source=$status
# CHECK: invalid_source=2

set -l reader (suspend --fd 4=recorded:$source:3 'sh -c "cat <&4"')
resume $reader
# CHECK: ok

# A recorded source is only a descriptor source when it is a command-form record. A stream record
# owns a producer job; taking its recorded descriptor would separate the endpoint from that
# producer. The form boundary is therefore checked before the descriptor map is inspected.
set -l stream (printf 'three\n' | suspend)
suspend --fd 4=recorded:$stream:0 'true' 2>/dev/null
echo stream_source=$status
# CHECK: stream_source=2

# A consumed command record has already yielded its one consumer; its entries are not available to
# another task even though the record remains observable.
set -l consumed (suspend --fd 3=socketpair 'sh -c "true"')
resume $consumed >/dev/null
suspend --fd 3=recorded:$consumed 'true' 2>/dev/null
echo consumed=$status
# CHECK: consumed=2

# The source record is consumed only as part of task construction. A malformed source and a later
# failing allocation must both leave its handle available and its entry recorded.
set -l ordering_source (suspend --fd 3=socketpair 'sh -c "echo ordered >&3"')

suspend --fd 4=recorded:$ordering_source:3 'echo "unterminated' &>/dev/null
echo malformed_source=$status
# CHECKERR: {{.*}} Unexpected end of string, quotes are not balanced
# CHECKERR: echo "unterminated
# CHECKERR: {{^}}     ^
# CHECK: malformed_source=2

# A wait resolves the handle without consuming it, so this proves the parse error left the record
# available; the source task may run while the wait observes its job.
wait $ordering_source 2>/dev/null
echo malformed_source_available=$status
# CHECK: malformed_source_available=0

# The allocation failure names its failing point, so the status cannot be confused with a source
# resolution error; the handle must still be available for the same non-consuming wait.
suspend --fd 4=recorded:$ordering_source:3 --fd 5=inherit:/no/such/path 'true'
echo later_allocation=$status
# CHECK: later_allocation=1
# CHECKERR: suspend: /no/such/path: cannot open

wait $ordering_source 2>/dev/null
echo allocation_source_available=$status
# CHECK: allocation_source_available=0

set -l reader (suspend --fd 4=recorded:$ordering_source:3 'sh -c "cat <&4"')
resume $reader
# CHECK: ordered

# After a successful take the entry is gone. A second task cannot take it again, while the first
# reader has already used it.
suspend --fd 4=recorded:$ordering_source:3 'true' 2>/dev/null
echo second_take=$status
# CHECK: second_take=2
