# Wait until the file exists and has content, within a bounded number of scheduler pumps.
function wait_file
    for attempt in (seq 200)
        test -s $argv[1]
        and return 0
        sleep 0.01
    end
    return 1
end
