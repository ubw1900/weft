#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextCategoryKind {
    SystemPrompt,
    Tools,
    Rules,
    Skills,
    Mcp,
    Conversation,
}

impl ContextCategoryKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::SystemPrompt => "系统提示词",
            Self::Tools => "工具定义",
            Self::Rules => "规则",
            Self::Skills => "技能",
            Self::Mcp => "MCP 与动态工具",
            Self::Conversation => "对话",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextCategory {
    pub kind: ContextCategoryKind,
    pub tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheUsage {
    pub read: u64,
    pub write: u64,
    pub uncached: u64,
    /// Hit rate in basis points (1/100 of a percent), `None` before any input was reported.
    pub basis_points: Option<u32>,
}

impl CacheUsage {
    /// Hit rate = cache reads / (cache reads + cache writes + uncached input).
    pub fn from_counts(read: u64, write: u64, uncached: u64) -> Self {
        let prompt = read.saturating_add(write).saturating_add(uncached);
        let basis_points = (prompt > 0)
            .then(|| (read.saturating_mul(10_000).saturating_add(prompt / 2) / prompt) as u32);
        Self {
            read,
            write,
            uncached,
            basis_points,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub used_tokens: u64,
    pub max_tokens: u64,
    pub categories: Vec<ContextCategory>,
    pub cache: CacheUsage,
}

pub fn estimate_tokens<'a>(texts: impl IntoIterator<Item = &'a str>) -> u64 {
    let units: u64 = texts
        .into_iter()
        .flat_map(str::chars)
        .map(|character| {
            let width = character.len_utf16() as u64;
            if character.is_ascii() {
                width * 273
            } else {
                width * 550
            }
        })
        .sum();
    units.div_ceil(1_000)
}

/// Scales counts proportionally to sum to `total`, distributing the rounding
/// remainder by largest fractional part.
pub fn scale_to_total(values: &mut [u64], total: u64) {
    let sum: u64 = values.iter().copied().sum();
    if sum == 0 || sum == total {
        return;
    }
    let original = values.to_vec();
    let mut assigned = 0_u64;
    for (slot, &value) in values.iter_mut().zip(original.iter()) {
        *slot = ((value as u128).saturating_mul(total as u128) / (sum as u128)) as u64;
        assigned += *slot;
    }
    let mut order = (0..values.len()).collect::<Vec<_>>();
    order.sort_by_key(|&index| {
        std::cmp::Reverse((original[index] as u128).saturating_mul(total as u128) % (sum as u128))
    });
    for index in order.into_iter().take((total - assigned) as usize) {
        values[index] += 1;
    }
}
