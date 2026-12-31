//! Estimates how the context window is split across prompt categories.
//!
//! Category sizes are character-based estimates; only `used_tokens` comes
//! from the provider. The conversation category absorbs the remainder.
pub use acp_thread::{CacheUsage, ContextBreakdown, ContextCategory, ContextCategoryKind};
use acp_thread::context_breakdown::{estimate_tokens, scale_to_total};
use language_model::TokenUsage;

pub(crate) struct ContextSources<'a> {
    pub system_prompt: &'a str,
    pub rules: Vec<&'a str>,
    pub skills: Vec<&'a str>,
    pub tools: Vec<String>,
    pub mcp_tools: Vec<String>,
}

const SYSTEM: usize = 0;
const TOOLS: usize = 1;
const RULES: usize = 2;
const SKILLS: usize = 3;
const MCP: usize = 4;
const SPECIAL_COUNT: usize = 5;

pub(crate) fn breakdown(
    used_tokens: u64,
    max_tokens: u64,
    sources: ContextSources,
    conversation_usage: TokenUsage,
) -> ContextBreakdown {
    let mut estimates = [0_u64; SPECIAL_COUNT];
    estimates[RULES] = estimate_tokens(sources.rules.iter().copied());
    estimates[SKILLS] = estimate_tokens(sources.skills.iter().copied());
    // Rules and skills are embedded in the rendered system prompt.
    estimates[SYSTEM] = estimate_tokens([sources.system_prompt])
        .saturating_sub(estimates[RULES] + estimates[SKILLS]);
    estimates[TOOLS] = estimate_tokens(sources.tools.iter().map(String::as_str));
    estimates[MCP] = estimate_tokens(sources.mcp_tools.iter().map(String::as_str));
    fit_special_estimates(&mut estimates, used_tokens);
    let conversation = used_tokens.saturating_sub(estimates.iter().sum::<u64>());

    let categories = [
        (ContextCategoryKind::SystemPrompt, estimates[SYSTEM]),
        (ContextCategoryKind::Tools, estimates[TOOLS]),
        (ContextCategoryKind::Rules, estimates[RULES]),
        (ContextCategoryKind::Skills, estimates[SKILLS]),
        (ContextCategoryKind::Mcp, estimates[MCP]),
        (ContextCategoryKind::Conversation, conversation),
    ]
    .into_iter()
    .map(|(kind, tokens)| ContextCategory { kind, tokens })
    .collect();

    ContextBreakdown {
        used_tokens,
        max_tokens,
        categories,
        cache: CacheUsage::from_counts(
            conversation_usage.cache_read_input_tokens,
            conversation_usage.cache_creation_input_tokens,
            conversation_usage.input_tokens,
        ),
    }
}

/// Scales special categories down proportionally when their estimate exceeds
/// the reported total, distributing the remainder by largest fractional part.
fn fit_special_estimates(estimates: &mut [u64; SPECIAL_COUNT], total: u64) {
    let special_total = estimates.iter().sum::<u64>();
    if special_total <= total {
        return;
    }
    scale_to_total(estimates, total);
}
