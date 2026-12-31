//! Source chunks.

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chunk {
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub language: Option<String>,
    pub content: String,
    pub enclosing_function: Option<String>,
}
