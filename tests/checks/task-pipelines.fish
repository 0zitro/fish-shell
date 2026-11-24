# RUN: %fish %s

# A generator and its consumer interleave: the producer writes one element at a time and the
# consumer reads it.
function numbers
    for n in 1 2 3
        printf '%s\n' $n
    end
end
numbers | while read line
    echo item $line
end
# CHECK: item 1
# CHECK: item 2
# CHECK: item 3

# A producer larger than the pipe blocks on its write and resumes when the consumer reads.
function many
    set -l i 0
    while test $i -lt 15000
        echo $i
        set i (math $i + 1)
    end
end
set -g seen 0
many | while read line
    set -g seen (math $seen + 1)
end
echo seen=$seen
# CHECK: seen=15000

# A command substitution is evaluated in the calling task and suspends it at a blocking stage.
function two-lines
    echo one
    echo two
end
set -l captured (two-lines | read line; echo got=$line)
echo captured=$captured
# CHECK: captured=got=one

# A lazy pipeline of task stages creates no process for its stages and finishes after the
# consumer closes.
function range
    set -l i $argv[1]
    while test $i -le $argv[2]
        printf '%s\n' $i
        set i (math $i + 1)
    end
end
function square
    math "$argv[1] * $argv[1]"
end
function map
    set -l f $argv[1]
    while read -l value
        $f $value
    end
end
function odd
    test (math "$argv[1] % 2") = 1
end
function filter
    set -l f $argv[1]
    while read -l value
        $f $value; and echo $value
    end
end
function take
    set -l remaining $argv[1]
    while test $remaining -gt 0; and read -l value
        echo $value
        set remaining (math $remaining - 1)
    end
end
range 1 3000 | map square | filter odd | take 3
# CHECK: 1
# CHECK: 9
# CHECK: 25

# A task's sequential writes to a merged destination keep their order.
function item
    string collect -- "$argv[1]"
    string collect -- "$argv[2]" >&2
end
begin
    item 1 a
    item 2 b
    item 3 c
end 2>&1 | cat
# CHECK: 1
# CHECK: a
# CHECK: 2
# CHECK: b
# CHECK: 3
# CHECK: c

# Merged output from concurrent tasks has unspecified interleaving; its lines are compared as a
# multiset.
set -l merged_file (mktemp)
begin
    echo alpha
    echo ALPHA >&2
end >>$merged_file 2>>$merged_file &
begin
    echo beta
    echo BETA >&2
end >>$merged_file 2>>$merged_file &
wait
sort $merged_file
# CHECK: ALPHA
# CHECK: BETA
# CHECK: alpha
# CHECK: beta
rm $merged_file
