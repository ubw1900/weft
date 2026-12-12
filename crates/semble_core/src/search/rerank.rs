//! Path priors applied to boosted scores.

use std::sync::LazyLock;

use regex::Regex;

/// Test file naming conventions per language; case-sensitive like the conventions themselves.
static TEST_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|/)(?:",
        r"test_[^/]*\.py|[^/]*_test\.py|[^/]*_test\.go|[^/]*_tests?\.rs|tests?(_?utils?)?\.rs",
        r"|[^/]*Tests?\.java|[^/]*Test\.php|[^/]*_spec\.rb|[^/]*_test\.rb",
        r"|[^/]*\.test\.[jt]sx?|[^/]*\.spec\.[jt]sx?|[^/]*\.test-d\.tsx?",
        r"|[^/]*Tests?\.kt|[^/]*Spec\.kt|[^/]*Tests?\.swift|[^/]*Spec\.swift|[^/]*Tests?\.cs",
        r"|test_[^/]*\.cpp|[^/]*_test\.cpp|test_[^/]*\.c|[^/]*_test\.c",
        r"|[^/]*Spec\.scala|[^/]*Suite\.scala|[^/]*Test\.scala",
        r"|[^/]*_test\.dart|test_[^/]*\.dart|[^/]*_spec\.lua|[^/]*_test\.lua|test_[^/]*\.lua",
        r"|test_helpers?[^/]*\.\w+",
        r")$"
    ))
    .expect("static test file regex")
});

static TEST_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|/)(?:tests?|__tests__|spec|testing)(?:/|$)").expect("static test dir regex")
});

static SECONDARY_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|/)(?:compat|_compat|legacy|docs?_src|fixtures?|benchmarks?)(?:/|$)")
        .expect("static secondary dir regex")
});

static EXAMPLE_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|/)(?:_?examples?|demos?|playground)(?:/|$)")
        .expect("static example dir regex")
});

pub(super) fn path_penalty(
    query: &str,
    has_exclusions: bool,
) -> impl Fn(&str, bool) -> f32 + use<> {
    let mut tests = false;
    let mut examples = false;
    let mut keywords = Vec::new();
    for word in
        query.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
    {
        let word = word.to_ascii_lowercase();
        match word.as_str() {
            "test" | "tests" | "testing" | "spec" | "specs" | "assertion" | "assertions" => {
                tests = true
            }
            "example" | "examples" | "demo" | "demos" | "playground" | "tutorial" => {
                examples = true
            }
            _ if !has_exclusions
                && word.len() >= 3
                && !super::boost::STOPWORDS.contains(&word.as_str()) =>
            {
                keywords.push(word)
            }
            _ => {}
        }
    }
    move |path, inline_test| penalty(path, tests, examples, inline_test, &keywords)
}

fn penalty(path: &str, tests: bool, examples: bool, inline_test: bool, keywords: &[String]) -> f32 {
    let value = path.replace('\\', "/");
    let mut penalty = 1.0;
    if inline_test || TEST_FILE.is_match(&value) || TEST_DIR.is_match(&value) {
        penalty *= if tests { 1.5 } else { 0.3 };
    }
    if let Some(directory) = SECONDARY_DIR.find(&value) {
        let name = directory.as_str().trim_matches('/').trim_start_matches('_');
        if !keywords
            .iter()
            .any(|word| word.starts_with(name.trim_end_matches('s')))
        {
            penalty *= 0.3;
        }
    } else if EXAMPLE_DIR.is_match(&value) {
        let named = std::path::Path::new(&value)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| keywords.iter().any(|word| word.eq_ignore_ascii_case(stem)));
        if examples {
            penalty *= 1.5;
        } else if !named {
            penalty *= 0.3;
        }
    }
    if value.ends_with(".d.ts") {
        penalty *= 0.7;
    }
    if !examples
        && matches!(
            value.rsplit('/').next(),
            Some("__init__.py" | "package-info.java")
        )
    {
        penalty *= 0.5;
    }
    penalty
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicitly_named_secondary_paths_keep_their_relevance() {
        let tests = path_penalty("the compatibility test", false);
        assert_eq!(tests("compat/test/item.ts", false), 1.5);
        assert_eq!(tests("legacy/test/item.ts", false), 1.5 * 0.3);
        let usage = path_penalty("where the client connects", false);
        assert_eq!(usage("examples/client.rs", false), 1.0);
        assert_eq!(usage("examples/server.rs", false), 0.3);
        let excluded = path_penalty("where the client connects", true);
        assert_eq!(excluded("examples/client.rs", false), 0.3);
    }

    #[test]
    fn penalizes_tests_and_secondary_files() {
        assert_eq!(
            path_penalty("find the assertion", false)("tests/input.ts", false),
            1.5
        );
        let penalty = path_penalty("open a file", false);
        assert_eq!(penalty("src/lib.rs", true), 0.3);
        let path_penalty = |path: &str| penalty(path, false);
        assert!(path_penalty("tests/search_test.rs") < path_penalty("src/search.rs"));
        assert_eq!(path_penalty("src/main/java/FooTest.java"), 0.3);
        assert_eq!(path_penalty("lib/foo_spec.rb"), 0.3);
        assert_eq!(path_penalty("docs_src/tutorial/app.py"), 0.3);
        assert_eq!(path_penalty("pkg/__init__.py"), 0.5);
        assert_eq!(path_penalty("src/contest.rs"), 1.0);
    }
}
