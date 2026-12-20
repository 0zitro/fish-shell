# RUN: %fish %s

# A block, a function stage, a block, a shared eval/source frame, a fresh command
# substitution and an inner block form a scope chain deeper than two levels. Every
# level shadows what it binds, bubbles what it leaves unbound, and restores its
# parent on return.
set -g directory (mktemp -d)
echo 'echo source-fd5 >&5' > $directory/source.fish

function deep_function
    echo function-out
    echo function-err >&2
    begin
        echo block-out
        eval 'echo eval-fd4 >&4'
        source $directory/source.fish
        set -l captured (begin
            echo sub-out
            echo sub-fd3 >&3
            echo sub-fd4 >&4
            echo sub-fd5 >&5
            echo sub-err >&2
            begin
                echo inner-fd4 >&4
                echo inner-fd5 >&5
            end 4>$directory/e.4
            echo sub-after-fd4 >&4
        end)
        echo captured=$captured
        echo block-fd3 >&3
        echo block-fd4 >&4
        echo block-fd5 >&5
    end 5>$directory/c.5
    echo function-fd3 >&3
    echo function-fd4 >&4
end

begin
    echo outer-out
    deep_function 1>$directory/b.out 3>$directory/b.3
    echo outer-after
    echo outer-fd3 >&3
    echo outer-fd4 >&4
end >$directory/a.out 2>$directory/a.err 3>$directory/a.3 4>$directory/a.4

echo a.out=(string join , -- (command cat $directory/a.out))
echo a.err=(string join , -- (command cat $directory/a.err))
echo a.3=(string join , -- (command cat $directory/a.3))
echo a.4=(string join , -- (command cat $directory/a.4))
echo b.out=(string join , -- (command cat $directory/b.out))
echo b.3=(string join , -- (command cat $directory/b.3))
echo c.5=(string join , -- (command cat $directory/c.5))
echo e.4=(string join , -- (command cat $directory/e.4))

# CHECK: a.out=outer-out,outer-after
# CHECK: a.err=function-err
# CHECK: a.3=outer-fd3
# CHECK: a.4=eval-fd4,sub-fd4,sub-after-fd4,block-fd4,function-fd4,outer-fd4
# CHECK: b.out=function-out,block-out,captured=sub-out
# CHECK: b.3=sub-fd3,block-fd3,function-fd3
# CHECK: c.5=source-fd5,sub-fd5,inner-fd5,block-fd5
# CHECK: e.4=inner-fd4
# CHECKERR: sub-err

command rm -rf $directory
