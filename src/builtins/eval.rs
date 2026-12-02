//! The eval builtin.

use super::prelude::*;
use crate::parse_constants::{ParseErrorList, ParseTreeFlags};
use crate::parse_tree::parse_source;
use fish_wcstringutil::join_strings;

pub fn eval(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let _ = streams;
    if args.len() <= 1 {
        return Ok(SUCCESS);
    }

    let source = join_strings(&args[1..], ' ');
    let mut errors = ParseErrorList::new();
    let Some(parsed) = parse_source(source.clone(), ParseTreeFlags::default(), Some(&mut errors))
    else {
        eprintf!("%s", parser.get_backtrace(&source, &errors));
        return Err(STATUS_ILLEGAL_CMD);
    };
    parser.queue_eval(parsed);
    Ok(SUCCESS)
}
