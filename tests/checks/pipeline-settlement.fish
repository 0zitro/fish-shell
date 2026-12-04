# RUN: %fish %s

# A foreground job settles in stage order: a later stage's completion does not overtake an earlier
# stage's process-exit event.
function anychild --on-process-exit 0
    echo PROCESS_EXIT $argv[3]
end
function anyjob --on-job-exit 0
    echo JOB_EXIT $argv[3]
end

sh -c 'sleep 0.1; exit 3' | command true
# CHECK: PROCESS_EXIT 3
# CHECK: PROCESS_EXIT 0
# CHECK: JOB_EXIT 0

functions --erase anychild anyjob

# A stage's recorded status is the status its command evaluated to. A write that finds the consumer
# gone is a transport outcome and does not replace it.
function producer
    for i in (seq 200)
        printf '%08d\n' $i
    end
end

set -l producer_flaps 0
for i in (seq 40)
    producer | command true
    test $pipestatus[1] = 0
    or set producer_flaps (math $producer_flaps + 1)
end
echo producer_flaps=$producer_flaps
# CHECK: producer_flaps=0
