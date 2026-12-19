use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

const RATCHET: &str = "tests/comments.ratchet";
const SCOPE: &[&str] = &["src", "tests", "examples", "android"];
const PRUNE_COMMAND: &str = "COMMENT_RATCHET=prune cargo test --locked --test comments";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    CLike { script: bool },
    Shell,
    Xml,
}

impl Language {
    fn of(path: &str) -> Option<Self> {
        match Path::new(path).extension()?.to_str()? {
            "rs" => Some(Self::Rust),
            "c" | "h" => Some(Self::CLike { script: false }),
            "ts" | "tsx" => Some(Self::CLike { script: true }),
            "sh" => Some(Self::Shell),
            "xml" => Some(Self::Xml),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    OuterDoc,
    InnerDoc,
}

struct Span {
    start: usize,
    end: usize,
    kind: Kind,
}

struct Lexed {
    chars: Vec<char>,
    code: Vec<char>,
    comments: Vec<Span>,
}

impl Lexed {
    fn enclosing_blocks(&self) -> Vec<Vec<String>> {
        let code = &self.code;
        let mut stack: Vec<String> = Vec::new();
        let mut boundary = 0;
        let mut enclosing = Vec::with_capacity(self.comments.len());
        let mut next = 0;
        for (at, &c) in code.iter().enumerate() {
            while next < self.comments.len() && self.comments[next].start == at {
                enclosing.push(stack.clone());
                next += 1;
            }
            match c {
                '{' => {
                    let header: String =
                        code[header_start(code, boundary, at)..at].iter().collect();
                    stack.push(header.split_whitespace().collect::<Vec<_>>().join(" "));
                    boundary = at + 1;
                }
                '}' => {
                    stack.pop();
                    boundary = at + 1;
                }
                ';' => boundary = at + 1,
                _ => {}
            }
        }
        enclosing.resize(self.comments.len(), Vec::new());
        enclosing
    }

    fn is_public_doc(&self, path: &str, comment: &Span, enclosing: &[String]) -> bool {
        match comment.kind {
            Kind::InnerDoc => path == "src/lib.rs",
            Kind::OuterDoc if path.starts_with("src/") => {
                opens_public(&self.code, skip_attributes(&self.code, comment.end))
                    || in_public_enum(enclosing)
            }
            _ => false,
        }
    }

    fn text_of(&self, comment: &Span) -> String {
        self.chars[comment.start..comment.end].iter().collect()
    }

    fn line_of(&self, at: usize) -> usize {
        self.chars[..at].iter().filter(|&&c| c == '\n').count() + 1
    }

    fn owns_its_line(&self, comment: &Span) -> bool {
        self.chars[..comment.start]
            .iter()
            .rev()
            .take_while(|&&c| c != '\n')
            .all(|c| c.is_whitespace())
    }

    fn safety_notes(&self) -> Vec<bool> {
        let comments = &self.comments;
        let mut allowed = vec![false; comments.len()];
        let mut i = 0;
        while i < comments.len() {
            let text = self.text_of(&comments[i]);
            let opens = match comments[i].kind {
                Kind::Plain => text.starts_with("// SAFETY:"),
                Kind::OuterDoc => text.trim_end() == "/// # Safety",
                Kind::InnerDoc => false,
            };
            if !opens {
                i += 1;
                continue;
            }
            let mut last = i;
            while let Some(next) = comments.get(last + 1) {
                let continues = next.kind == comments[i].kind
                    && self.owns_its_line(next)
                    && self.line_of(next.start) == self.line_of(comments[last].start) + 1;
                if !continues {
                    break;
                }
                last += 1;
            }
            let next_code = skip_attributes(&self.code, comments[last].end);
            let documents_unsafe = match comments[i].kind {
                Kind::Plain => statement_contains_unsafe(&self.code, next_code),
                Kind::OuterDoc => item_line(&self.code, next_code).contains("unsafe fn"),
                Kind::InnerDoc => false,
            };
            if documents_unsafe {
                allowed[i..=last].fill(true);
            }
            i = last + 1;
        }
        allowed
    }
}

struct Lexer {
    chars: Vec<char>,
    code: Vec<char>,
    comments: Vec<Span>,
    at: usize,
}

impl Lexer {
    fn new(source: &str) -> Self {
        let chars: Vec<char> = source.chars().collect();
        Self {
            code: chars.clone(),
            chars,
            comments: Vec::new(),
            at: 0,
        }
    }

    fn peek(&self, ahead: usize) -> char {
        self.chars.get(self.at + ahead).copied().unwrap_or('\0')
    }

    fn starts_with(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(i, c)| self.peek(i) == c)
    }

    fn blank(&mut self, start: usize, end: usize) {
        for c in &mut self.code[start..end] {
            if *c != '\n' {
                *c = ' ';
            }
        }
    }

    fn comment(&mut self, start: usize, kind: Kind) {
        self.blank(start, self.at);
        self.comments.push(Span {
            start,
            end: self.at,
            kind,
        });
    }

    fn line_comment(&mut self, kind: Kind) {
        let start = self.at;
        while self.at < self.chars.len() && self.peek(0) != '\n' {
            self.at += 1;
        }
        self.comment(start, kind);
    }

    fn block_comment(&mut self, nests: bool, kind: Kind) {
        let start = self.at;
        self.at += 2;
        let mut depth = 1;
        while self.at < self.chars.len() && depth > 0 {
            if self.starts_with("*/") {
                depth -= 1;
                self.at += 2;
            } else if nests && self.starts_with("/*") {
                depth += 1;
                self.at += 2;
            } else {
                self.at += 1;
            }
        }
        self.comment(start, kind);
    }

    fn quoted(&mut self, quote: char, ends_at_newline: bool) {
        self.at += 1;
        let start = self.at;
        while self.at < self.chars.len() {
            match self.peek(0) {
                '\\' => self.at += 2,
                '\n' if ends_at_newline => break,
                c if c == quote => break,
                _ => self.at += 1,
            }
        }
        self.at = self.at.min(self.chars.len());
        self.blank(start, self.at);
        self.at += 1;
    }

    fn until(&mut self, close: &str) {
        let start = self.at;
        while self.at < self.chars.len() && !self.starts_with(close) {
            self.at += 1;
        }
        self.blank(start, self.at);
        self.at += close.chars().count();
    }

    fn follows_identifier(&self) -> bool {
        self.at > 0 && {
            let before = self.chars[self.at - 1];
            before.is_alphanumeric() || before == '_'
        }
    }

    fn rust(mut self) -> Lexed {
        while self.at < self.chars.len() {
            if self.starts_with("//") {
                let kind = if self.starts_with("//!") {
                    Kind::InnerDoc
                } else if self.starts_with("///") && !self.starts_with("////") {
                    Kind::OuterDoc
                } else {
                    Kind::Plain
                };
                self.line_comment(kind);
            } else if self.starts_with("/*") {
                let kind = if self.starts_with("/*!") {
                    Kind::InnerDoc
                } else if self.starts_with("/**")
                    && !self.starts_with("/***")
                    && !self.starts_with("/**/")
                {
                    Kind::OuterDoc
                } else {
                    Kind::Plain
                };
                self.block_comment(true, kind);
            } else if !self.follows_identifier() && self.raw_string_prefix().is_some() {
                let (skip, hashes) = self.raw_string_prefix().unwrap_or_default();
                self.at += skip;
                self.until(&format!("\"{}", "#".repeat(hashes)));
            } else if !self.follows_identifier()
                && (self.starts_with("b\"") || self.starts_with("c\""))
            {
                self.at += 1;
                self.quoted('"', false);
            } else if !self.follows_identifier() && self.starts_with("b'") {
                self.at += 1;
                self.quoted('\'', false);
            } else if self.peek(0) == '"' {
                self.quoted('"', false);
            } else if self.peek(0) == '\'' && (self.peek(1) == '\\' || self.peek(2) == '\'') {
                self.quoted('\'', false);
            } else {
                self.at += 1;
            }
        }
        self.finish()
    }

    fn raw_string_prefix(&self) -> Option<(usize, usize)> {
        let letters = if self.starts_with("br") || self.starts_with("cr") {
            2
        } else if self.peek(0) == 'r' {
            1
        } else {
            return None;
        };
        let hashes = (0..).take_while(|&i| self.peek(letters + i) == '#').count();
        (self.peek(letters + hashes) == '"').then_some((letters + hashes + 1, hashes))
    }

    fn c_like(mut self, script: bool) -> Lexed {
        self.c_like_code(script, false);
        self.finish()
    }

    fn c_like_code(&mut self, script: bool, in_template: bool) {
        let mut depth = 0;
        while self.at < self.chars.len() {
            if self.starts_with("//") {
                self.line_comment(Kind::Plain);
            } else if self.starts_with("/*") {
                self.block_comment(false, Kind::Plain);
            } else if matches!(self.peek(0), '"' | '\'') {
                self.quoted(self.peek(0), true);
            } else if script && self.peek(0) == '`' {
                self.template();
            } else if script && self.peek(0) == '/' && self.regex_may_start() {
                self.regex();
            } else if in_template && self.peek(0) == '{' {
                depth += 1;
                self.at += 1;
            } else if in_template && self.peek(0) == '}' {
                if depth == 0 {
                    self.at += 1;
                    return;
                }
                depth -= 1;
                self.at += 1;
            } else {
                self.at += 1;
            }
        }
    }

    fn template(&mut self) {
        self.at += 1;
        let mut start = self.at;
        while self.at < self.chars.len() {
            if self.peek(0) == '\\' {
                self.at += 2;
            } else if self.peek(0) == '`' {
                break;
            } else if self.starts_with("${") {
                self.blank(start, self.at);
                self.at += 2;
                self.c_like_code(true, true);
                start = self.at;
            } else {
                self.at += 1;
            }
        }
        self.at = self.at.min(self.chars.len());
        self.blank(start, self.at);
        self.at += 1;
    }

    fn regex_may_start(&self) -> bool {
        let before: String = self.code[..self.at].iter().collect();
        let before = before.trim_end();
        match before.chars().last() {
            None => true,
            Some(c) if "(,=:[!&|?{};+-*%~^".contains(c) => true,
            Some(_) => [
                "return", "typeof", "case", "in", "of", "delete", "void", "yield", "await",
            ]
            .iter()
            .any(|word| {
                before.strip_suffix(word).is_some_and(|rest| {
                    !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
                })
            }),
        }
    }

    fn regex(&mut self) {
        self.at += 1;
        let start = self.at;
        let mut in_class = false;
        while self.at < self.chars.len() {
            match self.peek(0) {
                '\\' => self.at += 2,
                '\n' => break,
                '[' => {
                    in_class = true;
                    self.at += 1;
                }
                ']' => {
                    in_class = false;
                    self.at += 1;
                }
                '/' if !in_class => break,
                _ => self.at += 1,
            }
        }
        self.at = self.at.min(self.chars.len());
        self.blank(start, self.at);
        self.at += 1;
    }

    fn shell(mut self) -> Lexed {
        if self.starts_with("#!") {
            while self.at < self.chars.len() && self.peek(0) != '\n' {
                self.at += 1;
            }
        }
        while self.at < self.chars.len() {
            match self.peek(0) {
                '\\' => self.at += 2,
                '\'' => {
                    self.at += 1;
                    self.until("'");
                }
                '"' => self.quoted('"', false),
                '#' if self.at == 0
                    || self.chars[self.at - 1].is_whitespace()
                    || self.chars[self.at - 1] == ';' =>
                {
                    self.line_comment(Kind::Plain);
                }
                _ => self.at += 1,
            }
        }
        self.finish()
    }

    fn xml(mut self) -> Lexed {
        while self.at < self.chars.len() {
            if self.starts_with("<!--") {
                let start = self.at;
                while self.at < self.chars.len() && !self.starts_with("-->") {
                    self.at += 1;
                }
                self.at = (self.at + 3).min(self.chars.len());
                self.comment(start, Kind::Plain);
            } else {
                self.at += 1;
            }
        }
        self.finish()
    }

    fn finish(self) -> Lexed {
        Lexed {
            chars: self.chars,
            code: self.code,
            comments: self.comments,
        }
    }
}

fn lex(language: Language, source: &str) -> Lexed {
    let lexer = Lexer::new(source);
    match language {
        Language::Rust => lexer.rust(),
        Language::CLike { script } => lexer.c_like(script),
        Language::Shell => lexer.shell(),
        Language::Xml => lexer.xml(),
    }
}

fn skip_attributes(code: &[char], mut at: usize) -> usize {
    loop {
        while at < code.len() && code[at].is_whitespace() {
            at += 1;
        }
        let attribute = code.get(at) == Some(&'#')
            && (code.get(at + 1) == Some(&'[')
                || (code.get(at + 1) == Some(&'!') && code.get(at + 2) == Some(&'[')));
        if !attribute {
            return at;
        }
        let mut depth = 0;
        while at < code.len() {
            match code[at] {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        at += 1;
                        break;
                    }
                }
                _ => {}
            }
            at += 1;
        }
    }
}

fn item_line(code: &[char], at: usize) -> String {
    code[at..].iter().take_while(|&&c| c != '\n').collect()
}

fn statement_contains_unsafe(code: &[char], at: usize) -> bool {
    let snippet: String = code[at..]
        .iter()
        .take_while(|&&c| c != ';' && c != '{' && c != '}')
        .collect();
    snippet
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|token| token == "unsafe")
}

fn opens_public(code: &[char], at: usize) -> bool {
    let line = item_line(code, at);
    line.starts_with("pub") && line.chars().nth(3).is_some_and(char::is_whitespace)
}

fn header_start(code: &[char], boundary: usize, open: usize) -> usize {
    let mut depth = 0i32;
    let mut start = boundary;
    for (at, &c) in code.iter().enumerate().take(open).skip(boundary) {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => start = at + 1,
            _ => {}
        }
    }
    skip_attributes(code, start).min(open)
}

fn in_public_enum(enclosing: &[String]) -> bool {
    let is_variant = |header: &String| header.chars().all(|c| c.is_alphanumeric() || c == '_');
    match enclosing {
        [.., parent] if parent.starts_with("pub enum ") => true,
        [.., grandparent, parent] => grandparent.starts_with("pub enum ") && is_variant(parent),
        _ => false,
    }
}

struct Found {
    path: String,
    line: usize,
    text: String,
}

fn comments_in(path: &str, language: Language, source: &str) -> Vec<Found> {
    let lexed = lex(language, source);
    let enclosing = lexed.enclosing_blocks();
    let safety = if language == Language::Rust {
        lexed.safety_notes()
    } else {
        vec![false; lexed.comments.len()]
    };
    let mut found = Vec::new();
    for ((comment, enclosing), safety) in lexed.comments.iter().zip(&enclosing).zip(safety) {
        if safety || lexed.is_public_doc(path, comment, enclosing) {
            continue;
        }
        let first_line = lexed.line_of(comment.start);
        let text = lexed.text_of(comment);
        for (offset, line) in text.lines().enumerate() {
            let line = line.trim();
            if !line.is_empty() {
                found.push(Found {
                    path: path.to_owned(),
                    line: first_line + offset,
                    text: line.to_owned(),
                });
            }
        }
    }
    found
}

fn files(root: &Path) -> Vec<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .args(SCOPE)
        .output()
        .expect("the comment ratchet lists the repository's files with git");
    assert!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut files: Vec<String> = String::from_utf8(output.stdout)
        .expect("git lists UTF-8 paths")
        .split('\0')
        .filter(|path| !path.is_empty() && root.join(path).is_file())
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    files
}

fn all_comments(root: &Path) -> Vec<Found> {
    files(root)
        .into_iter()
        .filter_map(|path| Some((Language::of(&path)?, path)))
        .flat_map(|(language, path)| {
            let source = std::fs::read_to_string(root.join(&path)).unwrap_or_default();
            comments_in(&path, language, &source)
        })
        .collect()
}

type Counts = BTreeMap<(String, String), usize>;

fn read_ratchet(root: &Path) -> Counts {
    let mut counts = Counts::new();
    let text = std::fs::read_to_string(root.join(RATCHET)).unwrap_or_default();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (path, comment) = line.split_once('\t').unwrap_or((line, ""));
        *counts
            .entry((path.to_owned(), comment.to_owned()))
            .or_default() += 1;
    }
    counts
}

fn write_ratchet(root: &Path, counts: &Counts) {
    let mut text = String::new();
    for ((path, comment), &count) in counts {
        for _ in 0..count {
            text.push_str(&format!("{path}\t{comment}\n"));
        }
    }
    std::fs::write(root.join(RATCHET), text).expect("the ratchet is writable");
}

#[test]
fn code_has_no_new_comments() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mode = std::env::var("COMMENT_RATCHET").unwrap_or_default();
    let found = all_comments(root);
    if mode == "list" {
        for comment in &found {
            println!("{}:{}\t{}", comment.path, comment.line, comment.text);
        }
    }

    let allowed = read_ratchet(root);
    let mut seen = Counts::new();
    let mut new = Vec::new();
    for comment in &found {
        let key = (comment.path.clone(), comment.text.clone());
        let count = seen.entry(key.clone()).or_default();
        *count += 1;
        if *count > allowed.get(&key).copied().unwrap_or(0) {
            new.push(comment);
        }
    }
    let kept: Counts = allowed
        .iter()
        .map(|(key, &count)| (key.clone(), count.min(seen.get(key).copied().unwrap_or(0))))
        .filter(|&(_, count)| count > 0)
        .collect();
    let gone: usize = allowed.values().sum::<usize>() - kept.values().sum::<usize>();
    if mode == "prune" && gone > 0 {
        write_ratchet(root, &kept);
    }

    let mut problems = String::new();
    if !new.is_empty() {
        problems.push_str(&format!(
            "{} new comment lines. The code here carries no comments (docs/adr/0010-code-without-comments.md): \
             let names and types say what the code does, record why in an ADR, and file a shortcut as an issue. \
             Doc comments on `pub` items in src/ are the crate's documentation and are welcome.\n",
            new.len()
        ));
        for comment in &new {
            problems.push_str(&format!(
                "  {}:{}: {}\n",
                comment.path, comment.line, comment.text
            ));
        }
    }
    if gone > 0 && mode != "prune" {
        problems.push_str(&format!(
            "{gone} comment lines in {RATCHET} are gone from the code. Tighten the ratchet with `{PRUNE_COMMAND}` \
             and commit {RATCHET}.\n"
        ));
    }
    assert!(problems.is_empty(), "\n{problems}");
}

#[cfg(test)]
mod lexer {
    use super::*;

    fn texts(path: &str, source: &str) -> Vec<String> {
        comments_in(path, Language::of(path).unwrap(), source)
            .into_iter()
            .map(|found| found.text)
            .collect()
    }

    #[test]
    fn rust_strings_lifetimes_and_raw_strings_hide_no_comments() {
        let source = "fn f<'a>(x: &'a str) -> char {\n    let _ = \"// not\";\n    let _ = r#\"/* not \"# ;\n    let _ = '\"'; // yes\n    '/'\n}\n";
        assert_eq!(texts("src/x.rs", source), ["// yes"]);
    }

    #[test]
    fn rust_block_comments_nest() {
        assert_eq!(
            texts("tests/x.rs", "/* a /* b */\nc */ fn f() {}\n"),
            ["/* a /* b */", "c */"]
        );
    }

    #[test]
    fn public_docs_in_src_are_allowed_and_private_ones_are_not() {
        let source = "/// Public.\n#[derive(Debug)]\npub struct A;\n/// Crate.\npub(crate) fn b() {}\n/// Variant.\n#[non_exhaustive]\npub enum C {\n    /// Kept.\n    D,\n    #[non_exhaustive]\n    G {\n        /// Field.\n        h: u8,\n    },\n}\nenum E {\n    /// Private variant.\n    F,\n}\n";
        assert_eq!(
            texts("src/x.rs", source),
            ["/// Crate.", "/// Private variant."]
        );
        assert_eq!(texts("tests/x.rs", source).len(), 6);
    }

    #[test]
    fn safety_notes_on_unsafe_code_are_allowed() {
        let source = "/// Reads.\n///\n/// # Safety\n///\n/// Valid.\nunsafe fn f() {\n    // SAFETY: valid,\n    // as f says.\n    unsafe { g() };\n    // SAFETY: assigned from unsafe.\n    let _ = unsafe { g() };\n    // SAFETY: not actually unsafe.\n    let _ = 1;\n    // Plain.\n}\n/// # Safety\nfn h() {}\n";
        assert_eq!(
            texts("src/x.rs", source),
            [
                "/// Reads.",
                "///",
                "// SAFETY: not actually unsafe.",
                "// Plain.",
                "/// # Safety",
            ]
        );
    }

    #[test]
    fn scripts_know_templates_regexes_and_jsx_text() {
        let source = "const a = `${b /* yes */} // not`;\nconst r = /\\/\\/x\"/i; // yes too\n<Text>It's here</Text>\n{/* jsx */}\n";
        assert_eq!(
            texts("x.tsx", source),
            ["/* yes */", "// yes too", "/* jsx */"]
        );
    }

    #[test]
    fn shell_hashes_inside_words_and_quotes_are_not_comments() {
        let source = "#!/bin/sh\n# yes\necho \"# no\" '# no' ${#x} $# # yes too\n";
        assert_eq!(texts("x.sh", source), ["# yes", "# yes too"]);
    }

    #[test]
    fn xml_comments_are_flagged() {
        let source = "<manifest><!-- note --><uses-permission /></manifest>\n";
        assert_eq!(
            texts("android/AndroidManifest.xml", source),
            ["<!-- note -->"]
        );
    }
}
