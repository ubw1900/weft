//! Language detection and Tree-sitter parser selection.

mod catalog;
mod parser;

pub use catalog::detect_language;
pub use parser::parser_for;
