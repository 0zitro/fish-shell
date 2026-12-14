mod history_search;

mod input;
pub mod iothreads;
#[allow(clippy::module_inception)]
mod reader;

mod word_motion;

pub use reader::*;
pub(crate) use reader::{abandon_background_work, forget_inherited_state};
