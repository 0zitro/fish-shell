use super::prelude::*;
use crate::{
    builtins::Error,
    err_fmt, err_raw, err_str,
    fds::wopen_cloexec,
    nix::isatty,
    parser::Block,
    reader::{reader_read, reader_read_source},
    task_frame::{EvalFrame, EvalKind},
};
use fish_common::{FilenameRef, escape};
use fish_widestring::str2wcstring;
use libc::STDIN_FILENO;
use nix::{fcntl::OFlag, sys::stat::Mode};
use std::os::fd::AsRawFd as _;
use std::sync::Arc;

/// The  source builtin, sometimes called `.`. Evaluates the contents of a file in the current
/// context.
pub fn source(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let argc = args.len();

    let opts = HelpOnlyCmdOpts::parse(args, parser, streams)?;
    let cmd = match args.first() {
        Some(&cmd) => cmd,
        None => return Err(STATUS_INVALID_ARGS),
    };

    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    // If we open a file, this ensures it stays open until the end of scope.
    let opened_file;

    // The fd that we read from, either from opened_fd or stdin.
    let fd;
    let func_filename;
    let optind = opts.optind;

    if argc == optind || args[optind] == "-" {
        if streams.is_stdin_closed() {
            err_str!(Error::STDIN_CLOSED).cmd(cmd).finish(streams);
            return Err(STATUS_CMD_ERROR);
        }
        // Either a bare `source` which means to implicitly read from stdin or an explicit `-`.
        if argc == optind && isatty(streams.stdin_fd()) {
            // Don't implicitly read from the terminal.
            err_str!("missing filename argument or input redirection")
                .cmd(cmd)
                .finish(streams);
            return Err(STATUS_CMD_ERROR);
        }
        func_filename = FilenameRef::new(L!("-").to_owned());
        fd = streams.stdin_fd();
    } else {
        match wopen_cloexec(args[optind], OFlag::O_RDONLY, Mode::empty()) {
            Ok(file) => {
                opened_file = file;
            }
            Err(err) => {
                let esc = escape(args[optind]);
                err_fmt!("Error encountered while sourcing file '%s':", &esc)
                    .append_to_msg('\n')
                    .append_to_msg(&err_raw!(str2wcstring(err.desc())).cmd(cmd).to_string())
                    .cmd(cmd)
                    .finish(streams);

                return Err(STATUS_CMD_ERROR);
            }
        }

        fd = opened_file.as_raw_fd();

        func_filename = FilenameRef::new(args[optind].to_owned());
    }

    assert!(fd >= 0, "Should have a valid fd");

    // Construct argv for the sourced file from our remaining args.
    // This is slightly subtle. If this is a bare `source` with no args then `argv + optind` already
    // points to the end of argv. Otherwise we want to skip the file name to get to the args if any.
    let remaining_args = &args[optind + if argc == optind { 0 } else { 1 }..];
    let argv_list: Vec<WString> = remaining_args.iter().map(|&arg| arg.to_owned()).collect();

    // A task evaluates the file in its own frames: the file's block, filename, scope and arguments
    // belong to that evaluation, so a suspension inside the file is the task's. The session and an
    // interactive read evaluate the file in a native call.
    let interactive = fd == STDIN_FILENO && isatty(STDIN_FILENO);
    let framed = !interactive && !parser.current_task_is_session();
    let retval = if framed {
        match reader_read_source(parser, fd) {
            Ok(contents) => {
                queue_file_evaluation(parser, Arc::clone(&func_filename), argv_list, contents)
            }

            Err(err) => Err(err),
        }
    } else {
        let sb = parser.push_block(Block::source_block(func_filename.clone()));
        let _filename_push = parser
            .current_filename
            .scoped_replace(Some(func_filename.clone()));
        parser.vars().set_argv(argv_list, parser.is_repainting());
        let retval = reader_read(parser, fd, streams.descriptors);
        parser.pop_block(sb);
        retval
    };

    match retval {
        Ok(_) => BuiltinResult::from_dynamic(parser.last_status()),
        Err(err) => {
            let esc = escape(&func_filename);
            err_fmt!(
                "Error while reading file '%s'",
                if esc == "-" { L!("<stdin>") } else { &esc }
            )
            .cmd(cmd)
            .finish(streams);
            Err(err)
        }
    }
}

/// Queue the file the `source` builtin read as the stage's child evaluation.
///
/// The file's text is parsed before it is queued, so a syntax error is the command's failure and the
/// backtrace names the file. The evaluation itself establishes the file's block, filename, scope and
/// `$argv` when it starts.
fn queue_file_evaluation(
    parser: &mut Parser,
    filename: FilenameRef,
    argv: Vec<WString>,
    contents: WString,
) -> Result<(), ErrorCode> {
    let parsed = {
        let _filename_push = parser
            .current_filename
            .scoped_replace(Some(filename.clone()));
        match parser.parse_file_source(&contents) {
            Ok(parsed) => parsed,
            Err(message) => {
                eprintf!("%s", message);
                return Err(STATUS_CMD_ERROR);
            }
        }
    };
    parser.queue_eval(EvalFrame {
        jobs: parsed.top_job_list(),
        kind: EvalKind::File {
            filename,
            argv,
            file: None,
        },
        block_id: None,
    });
    Ok(())
}
