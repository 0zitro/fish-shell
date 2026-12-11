use std::ops::ControlFlow;

use super::prelude::*;
use super::r#return::parse_return_value;

/// Function for handling the exit builtin.
pub fn exit(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let retval = match parse_return_value(args, parser, streams) {
        ControlFlow::Continue(r) => r,
        ControlFlow::Break(result) => return result,
    };

    // Only the process's own evaluation ends the shell; a file evaluation ends the file, not its
    // task; any other task finishes here.
    if parser.current_task_is_evaluation_root() || parser.is_evaluating_file() {
        parser.libdata_mut().exit_current_script = true;
    } else {
        parser.finish_current_task_with_status(retval);
    }

    BuiltinResult::from_dynamic(retval)
}
