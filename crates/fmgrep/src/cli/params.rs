//! `query` params: a search's flags on the wire.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::expr::Expr;
use crate::filter::{PathFilter, SearchPath};
use crate::manifest::Manifest;
use crate::matching::{Brief, MatchMode, Print, QueryOutput};
use crate::output::{Format, OutputConfig};
use crate::query::QueryRequest;

/// Every field but `terms` is optional; `terms` may be omitted only when
/// `expr` is given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryParams {
    #[serde(default)]
    pub terms: Vec<String>,
    /// Exclusive with non-empty `terms` and with `regex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<Expr>,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub ignore_case: bool,
    /// `-w`: a match must be a whole word.
    #[serde(default, skip_serializing_if = "is_false")]
    pub word_regexp: bool,
    /// `-x`: a match must be a whole line; it wins over `word_regexp`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub line_regexp: bool,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default)]
    pub dotall: bool,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Context::is_zero")]
    pub context: Context,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub line_numbers: bool,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub heading: bool,
    #[serde(default, skip_serializing_if = "Color::is_never")]
    pub color: Color,
    /// `-g`, in argv order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub globs: Vec<String>,
    /// `--iglob`, after `globs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iglobs: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub glob_case_insensitive: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<SearchPath>,
    /// The client's working directory: what rg strips before matching globs
    /// under `paths`; without `paths`, the search's scope when it lies in the
    /// tree.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// False for one file PATH, as in rg.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub filename: bool,
    /// Rendering modes: send one frame per output event (the corpus, a
    /// term's start and end, each matching file) before the response.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream: bool,
    /// With `stream`: send what a local search prints, in frames of up to
    /// 64 KiB, in place of one frame per event. A client that prints the
    /// server's output as it is has no use for the events.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rendered: bool,
    /// With `rendered` statistics, the files and bytes the client searched,
    /// none of which matched: the server adds them to its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_corpus: Option<(usize, u64)>,
    /// Print rg's statistics after each term's output, in modes that print them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stats: bool,
    /// The manifest format the client reads: a server of another refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<u32>,
    /// The served commit the client compared its checkout with: a server
    /// that serves another, or none, refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The skip list: the files the server leaves out because the client
    /// searches them itself; root-relative paths, `d/` for a subtree. It
    /// needs `commit` and `stream`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
}

/// What a request produces: the report (`counts`) or the
/// local stdout of lines, `-l`, `-c`, `--count-matches`, `-o` and
/// `--json --matches`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Counts,
    Lines,
    Files,
    Count,
    CountMatches,
    Only,
    JsonMatches,
}

impl QueryParams {
    /// Whether the rendered output holds the corpus: rg's statistics, or the
    /// summary of `--json --matches`.
    pub fn rendered_corpus(&self) -> bool {
        self.rendered
            && ((self.stats && self.mode.prints_stats()) || self.mode == Mode::JsonMatches)
    }
}

impl Mode {
    /// The modes that print rg's `--stats`; `--json` and the index's
    /// counts print what they print without it.
    pub fn prints_stats(self) -> bool {
        matches!(
            self,
            Self::Lines | Self::Only | Self::Files | Self::Count | Self::CountMatches
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Context {
    pub before: usize,
    pub after: usize,
}

impl Context {
    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

/// `auto` is the client's to resolve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    #[default]
    Never,
    Always,
}

impl Color {
    fn is_never(&self) -> bool {
        *self == Self::Never
    }
}

fn yes() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl Default for QueryParams {
    fn default() -> Self {
        Self {
            terms: Vec::new(),
            expr: None,
            regex: false,
            ignore_case: false,
            word_regexp: false,
            line_regexp: false,
            multiline: false,
            dotall: false,
            mode: Mode::Counts,
            context: Context::default(),
            line_numbers: true,
            heading: true,
            color: Color::Never,
            globs: Vec::new(),
            iglobs: Vec::new(),
            glob_case_insensitive: false,
            paths: Vec::new(),
            cwd: String::new(),
            filename: true,
            stream: false,
            rendered: false,
            render_corpus: None,
            stats: false,
            format: None,
            commit: None,
            skip: Vec::new(),
        }
    }
}

impl QueryParams {
    /// Without `paths`, rg's scope: only the subtree of `cwd` when it lies
    /// below `tree`.
    pub fn scope(&mut self, tree: Option<&Path>) {
        if !self.paths.is_empty() || self.cwd.is_empty() {
            return;
        }
        let Some(tree) = tree.and_then(|t| std::fs::canonicalize(t).ok()) else {
            return;
        };
        let Ok(rel) = Path::new(&self.cwd).strip_prefix(&tree) else {
            return;
        };
        let parts: Option<Vec<&str>> = rel
            .components()
            .map(|c| match c {
                Component::Normal(c) => c.to_str(),
                _ => None,
            })
            .collect();
        if let Some(parts) = parts.filter(|p| !p.is_empty()) {
            self.paths = vec![SearchPath {
                path: parts.join("/"),
                name: String::new(),
            }];
        }
    }

    pub fn request<'a>(
        &'a self,
        index_dir: &'a Path,
        manifest: &'a Manifest,
        corpus_root: Option<&'a Path>,
    ) -> Result<QueryRequest<'a>, String> {
        Ok(QueryRequest {
            index_dir,
            manifest,
            corpus_root,
            regex: self.regex,
            mode: MatchMode {
                multiline: self.multiline,
                dotall: self.dotall,
                ignore_case: self.ignore_case,
                word: self.word_regexp,
                line: self.line_regexp,
            },
            terms: &self.terms,
            expr: self.expr.as_ref(),
            output: self.output(),
            filter: self.filter()?,
            report_none: self.commit.is_some(),
            plans: crate::verbose::plans(),
        })
    }

    pub fn filter(&self) -> Result<Option<PathFilter>, String> {
        PathFilter::new(
            &self.globs,
            &self.iglobs,
            self.glob_case_insensitive,
            &self.paths,
            &self.cwd,
        )
    }

    fn output(&self) -> QueryOutput {
        match self.mode {
            Mode::Counts => QueryOutput::Counts,
            Mode::Lines | Mode::Only | Mode::JsonMatches => QueryOutput::Matches(Print {
                before: self.context.before,
                after: self.context.after,
                line_numbers: self.line_numbers,
                only_matching: self.mode == Mode::Only,
                color: self.color == Color::Always,
                path: self.filename && !self.heading,
                json: self.mode == Mode::JsonMatches,
                stats: self.stats && self.mode.prints_stats(),
            }),
            Mode::Files => QueryOutput::Summary {
                kind: Brief::Files,
                stats: self.stats,
            },
            Mode::Count => QueryOutput::Summary {
                kind: Brief::Count,
                stats: self.stats,
            },
            Mode::CountMatches => QueryOutput::Summary {
                kind: Brief::CountMatches,
                stats: self.stats,
            },
        }
    }

    /// The printer config of a human search, local or served.
    pub fn output_config(&self) -> OutputConfig {
        OutputConfig {
            format: match self.mode {
                Mode::Count | Mode::CountMatches => Format::Count,
                Mode::Files => Format::FilesWithMatches,
                _ => Format::Lines,
            },
            heading: self.heading,
            context: !self.context.is_zero(),
            color: self.color == Color::Always,
            banner: self.terms.len() > 1,
            filename: self.filename,
            stats: self.stats && self.mode.prints_stats(),
        }
    }
}

#[cfg(test)]
mod tests;
