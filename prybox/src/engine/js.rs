//! A small, forgiving JavaScript lexer.
//!
//! It isn't a parser. It knows just enough about JavaScript (strings, template literals, comments,
//! regular expressions, and bracket nesting) to answer three questions the REPL asks on every
//! keystroke or evaluation:
//!
//! - is the input complete, or should `Enter` insert a newline ([`is_complete`])?
//! - how should each token be colored ([`tokenize`])?
//! - which top-level `let`/`const` declarations can be relaxed to `var`, so that redeclaring a
//!   variable in a later REPL turn doesn't throw ([`relax_top_level_declarations`])?

/// The kind of a lexed token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// A reserved word such as `const`, `await`, or `return`.
    Keyword,
    /// `true`, `false`, `null`, `undefined`, `NaN`, `Infinity`.
    Literal,
    /// Any other identifier.
    Ident,
    /// A numeric literal.
    Number,
    /// A single- or double-quoted string, or a template literal's text.
    String,
    /// A comment.
    Comment,
    /// A regular expression literal.
    Regex,
    /// Punctuation and operators.
    Punct,
    /// Whitespace, including newlines.
    Whitespace,
}

/// A token's kind and byte range in the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// What the token is.
    pub kind: TokenKind,
    /// Byte offset of the token's first byte.
    pub start: usize,
    /// Byte offset just past the token's last byte.
    pub end: usize,
    /// How many brackets enclose the token.
    pub depth: usize,
}

const KEYWORDS: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "of",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

const LITERALS: &[&str] = &["true", "false", "null", "undefined", "NaN", "Infinity"];

/// Keywords after which a `/` starts a regular expression rather than a division.
const REGEX_PRECEDING_KEYWORDS: &[&str] = &[
    "return",
    "typeof",
    "instanceof",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "case",
    "do",
    "else",
    "await",
    "yield",
];

/// The lexer's result: the tokens, and what was still open when the input ended.
#[derive(Debug, Default)]
pub struct Lexed {
    /// Every token, in order, covering the whole input.
    pub tokens: Vec<Token>,
    /// Brackets that were opened and not closed, innermost last. A template literal's `${` is `$`.
    pub open: Vec<char>,
    /// The input ended inside a string, a template literal, a block comment, or a regex.
    pub unterminated: bool,
    /// A closing bracket didn't match an opening one. Evaluating will report the syntax error.
    pub mismatched: bool,
    /// A `'` or `"` string or a regex wasn't closed on its line. JavaScript can't continue one on
    /// the next line, so evaluating will report the syntax error.
    pub broken: bool,
}

/// Lex `source` into tokens.
#[must_use]
pub fn tokenize(source: &str) -> Lexed {
    let bytes = source.as_bytes();
    let mut lexed = Lexed::default();
    // `{`, `(`, `[`, or `$` for a template literal substitution, and `` ` `` for template text...
    let mut stack: Vec<char> = Vec::new();
    let mut i = 0;
    // Whether a `/` here would start a regex, based on the previous significant token...
    let mut regex_allowed = true;

    let push = |lexed: &mut Lexed, kind, start, end, depth| {
        lexed.tokens.push(Token {
            kind,
            start,
            end,
            depth,
        })
    };

    while i < bytes.len() {
        let depth = stack.iter().filter(|c| **c != '`').count();

        // Inside a template literal's text...
        if stack.last() == Some(&'`') {
            let start = i;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'`' => {
                        i += 1;
                        stack.pop();
                        closed = true;
                        break;
                    }
                    b'$' if bytes.get(i + 1) == Some(&b'{') => {
                        i += 2;
                        stack.push('$');
                        closed = true;
                        break;
                    }
                    _ => i += 1,
                }
            }
            let end = i.min(bytes.len());
            push(&mut lexed, TokenKind::String, start, end, depth);
            if !closed {
                lexed.unterminated = true;
            }
            regex_allowed = false;
            continue;
        }

        let c = bytes[i];
        let start = i;

        if c.is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            push(&mut lexed, TokenKind::Whitespace, start, i, depth);
            continue;
        }

        if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            push(&mut lexed, TokenKind::Comment, start, i, depth);
            continue;
        }

        if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            push(&mut lexed, TokenKind::Comment, start, i.min(bytes.len()), depth);
            if !closed {
                lexed.unterminated = true;
            }
            continue;
        }

        if c == b'\'' || c == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'\n' => break,
                    q if q == c => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    _ => i += 1,
                }
            }
            push(&mut lexed, TokenKind::String, start, i.min(bytes.len()), depth);
            if !closed {
                lexed.unterminated = true;
                lexed.broken = true;
            }
            regex_allowed = false;
            continue;
        }

        if c == b'`' {
            stack.push('`');
            i += 1;
            push(&mut lexed, TokenKind::String, start, i, depth);
            continue;
        }

        if c == b'/' && regex_allowed {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'[' => {
                        in_class = true;
                        i += 1;
                    }
                    b']' => {
                        in_class = false;
                        i += 1;
                    }
                    b'\n' => break,
                    b'/' if !in_class => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    _ => i += 1,
                }
            }
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            push(&mut lexed, TokenKind::Regex, start, i.min(bytes.len()), depth);
            if !closed {
                lexed.unterminated = true;
                lexed.broken = true;
            }
            regex_allowed = false;
            continue;
        }

        if c.is_ascii_digit() || (c == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_') {
                i += 1;
            }
            push(&mut lexed, TokenKind::Number, start, i, depth);
            regex_allowed = false;
            continue;
        }

        if is_ident_start(c) {
            while i < bytes.len() && is_ident_part(bytes[i]) {
                i += 1;
            }
            let word = &source[start..i];
            let kind = if KEYWORDS.contains(&word) {
                TokenKind::Keyword
            } else if LITERALS.contains(&word) {
                TokenKind::Literal
            } else {
                TokenKind::Ident
            };
            push(&mut lexed, kind, start, i, depth);
            regex_allowed = kind == TokenKind::Keyword && REGEX_PRECEDING_KEYWORDS.contains(&word);
            continue;
        }

        // Punctuation...
        i += 1;
        match c {
            b'(' | b'[' | b'{' => {
                stack.push(c as char);
                push(&mut lexed, TokenKind::Punct, start, i, depth);
                regex_allowed = true;
            }
            b')' | b']' | b'}' => {
                let expected = match c {
                    b')' => '(',
                    b']' => '[',
                    _ => '{',
                };
                match stack.last() {
                    Some('$') if c == b'}' => {
                        stack.pop();
                        // Back in the template literal's text...
                    }
                    Some(open) if *open == expected => {
                        stack.pop();
                    }
                    _ => lexed.mismatched = true,
                }
                push(&mut lexed, TokenKind::Punct, start, i, depth.saturating_sub(1));
                regex_allowed = false;
            }
            _ => {
                // Merge runs of operator characters, such as `=>` or `===`, but not into a `/`
                // that starts a comment or a regex, as in `x=/a/`...
                while i < bytes.len() && is_operator(bytes[i]) && bytes[i] != b'/' && is_operator(c) {
                    i += 1;
                }
                let op = &source[start..i];
                push(&mut lexed, TokenKind::Punct, start, i, depth);
                regex_allowed = !matches!(op, "++" | "--");
            }
        }
    }

    lexed.open = stack.into_iter().filter(|c| *c != '`').collect();
    lexed
}

/// Whether the input is a complete statement that `Enter` should run.
///
/// The input is incomplete inside an unclosed bracket, string, template literal, or block
/// comment, and when it ends with a token that needs a right-hand side, such as `,`, `.`, `=>`,
/// or a binary operator. Mismatched brackets count as complete, so the engine reports the syntax
/// error instead of trapping the user in multiline mode.
#[must_use]
pub fn is_complete(source: &str) -> bool {
    if source.trim().is_empty() {
        return true;
    }

    // A trailing backslash continues the line...
    if source.trim_end().ends_with('\\') {
        return false;
    }

    let lexed = tokenize(source);
    if lexed.mismatched || lexed.broken {
        return true;
    }
    if lexed.unterminated || !lexed.open.is_empty() {
        return false;
    }

    let last = lexed
        .tokens
        .iter()
        .rev()
        .find(|token| !matches!(token.kind, TokenKind::Whitespace | TokenKind::Comment));

    match last {
        Some(token) if token.kind == TokenKind::Punct => {
            let op = &source[token.start..token.end];
            !matches!(
                op,
                "," | "."
                    | "?."
                    | "=>"
                    | "="
                    | "+"
                    | "-"
                    | "*"
                    | "/"
                    | "%"
                    | "**"
                    | "&&"
                    | "||"
                    | "??"
                    | "&"
                    | "|"
                    | "^"
                    | "<"
                    | ">"
                    | "<="
                    | ">="
                    | "=="
                    | "==="
                    | "!="
                    | "!=="
                    | "?"
                    | ":"
                    | "+="
                    | "-="
                    | "*="
                    | "/="
                    | "!"
            )
        }
        _ => true,
    }
}

/// Rewrite top-level `let` and `const` declarations as `var`.
///
/// QuickJS keeps a REPL turn's top-level `let` and `const` bindings for later turns, which is what
/// a REPL wants, but it also rejects declaring the same name again, which is annoying when you
/// re-run an edited line from history. `var` may be redeclared, so the REPL relaxes top-level
/// declarations. `const` becomes `var  ` (padded), so error columns stay accurate. Declarations
/// inside blocks, functions, and classes keep their meaning.
#[must_use]
pub fn relax_top_level_declarations(source: &str) -> String {
    let lexed = tokenize(source);
    let mut out = String::with_capacity(source.len());
    let mut copied = 0;
    let mut previous_significant: Option<&Token> = None;
    let mut newline_since_previous = true;

    for token in &lexed.tokens {
        match token.kind {
            TokenKind::Whitespace => {
                if source[token.start..token.end].contains('\n') {
                    newline_since_previous = true;
                }
                continue;
            }
            TokenKind::Comment => continue,
            _ => {}
        }

        let word = &source[token.start..token.end];
        if token.kind == TokenKind::Keyword && token.depth == 0 && matches!(word, "let" | "const") {
            let statement_start = match previous_significant {
                None => true,
                Some(previous) => {
                    let text = &source[previous.start..previous.end];
                    text == ";" || text == "}" || newline_since_previous
                }
            };
            if statement_start && declares_binding(source, &lexed.tokens, token) {
                out.push_str(&source[copied..token.start]);
                out.push_str(if word == "let" { "var" } else { "var  " });
                copied = token.end;
            }
        }

        previous_significant = Some(token);
        newline_since_previous = false;
    }

    out.push_str(&source[copied..]);
    out
}

/// End a top-level line with `;` when the next line starts with `(`, `[`, or a template literal.
///
/// JavaScript's automatic semicolon insertion doesn't end a statement before those, so a pasted
/// block such as
///
/// ```js
/// await queue.dispatchSync("ReindexBook", { book_id: 1 })
/// (await db.books.find(1)).reindex_count
/// ```
///
/// would call the first line's result as a function. A REPL user means two statements, so the
/// REPL adds the semicolon. It does so only between complete top-level lines, after a value
/// (an identifier, literal, string, or closing bracket), so `await\n(x)` and multi-line calls
/// keep their meaning. The semicolon goes at the end of the line, so line and column numbers in
/// errors don't move.
#[must_use]
pub fn guard_line_starts(source: &str) -> String {
    let lexed = tokenize(source);
    let mut insertions = Vec::new();
    let mut previous: Option<&Token> = None;
    let mut before_previous: Option<&Token> = None;
    let mut newline_since_previous = false;
    // Inside the parentheses of `if (..)`, `for (..)`, `while (..)`, or `with (..)`, whose `)`
    // a statement follows rather than ends...
    let mut in_control = false;
    let mut closes_control = None;

    for token in &lexed.tokens {
        match token.kind {
            TokenKind::Whitespace => {
                if source[token.start..token.end].contains('\n') {
                    newline_since_previous = true;
                }
                continue;
            }
            TokenKind::Comment => continue,
            _ => {}
        }

        let text = &source[token.start..token.end];
        if token.depth == 0 && token.kind == TokenKind::Punct {
            let word = |token: Option<&Token>| {
                token
                    .filter(|t| t.kind == TokenKind::Keyword)
                    .map(|t| &source[t.start..t.end])
            };
            let control = matches!(word(previous), Some("if" | "for" | "while" | "with"))
                || (word(previous) == Some("await") && word(before_previous) == Some("for"));
            if text == "(" && control {
                in_control = true;
            } else if text == ")" && in_control {
                in_control = false;
                closes_control = Some(token.start);
            }
        }
        let hazardous_start = token.depth == 0
            && ((token.kind == TokenKind::Punct && (text == "(" || text == "["))
                || (token.kind == TokenKind::String && text.starts_with('`')));

        if let Some(previous_token) = previous {
            let previous_text = &source[previous_token.start..previous_token.end];
            let ends_value = previous_token.depth == 0
                && match previous_token.kind {
                    TokenKind::Ident | TokenKind::Literal | TokenKind::Number | TokenKind::Regex => true,
                    TokenKind::String => previous_text.ends_with(['\'', '"', '`']),
                    TokenKind::Punct => {
                        matches!(previous_text, ")" | "]" | "}") && closes_control != Some(previous_token.start)
                    }
                    _ => false,
                };
            if newline_since_previous && hazardous_start && ends_value {
                insertions.push(previous_token.end);
            }
        }

        before_previous = previous;
        previous = Some(token);
        newline_since_previous = false;
    }

    if insertions.is_empty() {
        return source.to_owned();
    }
    let mut out = String::with_capacity(source.len() + insertions.len());
    let mut copied = 0;
    for position in insertions {
        out.push_str(&source[copied..position]);
        out.push(';');
        copied = position;
    }
    out.push_str(&source[copied..]);
    out
}

/// Whether the `let`/`const` token is followed by a binding (an identifier or a destructuring
/// pattern), rather than being used as an identifier itself (`let = 5`).
fn declares_binding(source: &str, tokens: &[Token], keyword: &Token) -> bool {
    tokens
        .iter()
        .skip_while(|token| token.start <= keyword.start)
        .find(|token| !matches!(token.kind, TokenKind::Whitespace | TokenKind::Comment))
        .is_some_and(|next| match next.kind {
            TokenKind::Ident | TokenKind::Keyword | TokenKind::Literal => true,
            TokenKind::Punct => matches!(&source[next.start..next.end], "[" | "{"),
            _ => false,
        })
}

/// The identifier chain that ends at `position`, such as `db.books.where` in `await db.books.where`.
///
/// The REPL's completer uses it to decide what to suggest.
#[must_use]
pub fn chain_before(source: &str, position: usize) -> &str {
    let bytes = source.as_bytes();
    let end = position.min(bytes.len());
    let mut start = end;
    while start > 0 {
        let c = bytes[start - 1];
        if is_ident_part(c) || c == b'.' {
            start -= 1;
        } else {
            break;
        }
    }
    &source[start..end]
}

const fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80
}

const fn is_ident_part(c: u8) -> bool {
    is_ident_start(c) || c.is_ascii_digit()
}

const fn is_operator(c: u8) -> bool {
    matches!(
        c,
        b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'!' | b'<' | b'>' | b'?' | b'.' | b':'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_statements() {
        assert!(is_complete("1 + 1"));
        assert!(is_complete("await Books.count()"));
        assert!(is_complete("let x = { a: 1 }"));
        assert!(is_complete("`a ${b} c`"));
        assert!(is_complete("x++"));
        assert!(is_complete("'it''s'"));
        assert!(is_complete("/a{2}/.test('aa')"));
        assert!(is_complete("a / b / c"));
        assert!(is_complete(""));
        assert!(is_complete("// just a comment"));
    }

    #[test]
    fn incomplete_statements() {
        assert!(!is_complete("function f() {"));
        assert!(!is_complete("Books.where('id', 1)."));
        assert!(!is_complete("[1, 2,"));
        assert!(!is_complete("`template ${"));
        assert!(!is_complete("`multi\nline"));
        assert!(!is_complete("/* open comment"));
        assert!(!is_complete("const x ="));
        assert!(!is_complete("items.map(x =>"));
        assert!(!is_complete("'continued \\"));
    }

    #[test]
    fn a_string_cut_off_at_its_line_is_left_to_the_engine() {
        assert!(is_complete("'unterminated"));
        assert!(is_complete("await User.where('name, 'A').count()\n'"));
        assert!(is_complete("/hello"));
        assert!(is_complete("const re=/a{/"));
        assert!(is_complete("let x = 1+// it's\n2"));
    }

    #[test]
    fn mismatched_brackets_are_left_to_the_engine() {
        assert!(is_complete("foo())"));
        assert!(is_complete("}"));
    }

    #[test]
    fn regex_with_braces_does_not_open_a_block() {
        assert!(is_complete("const re = /[{(]/g"));
        assert!(is_complete("'x'.replace(/}/g, '')"));
    }

    #[test]
    fn relaxes_only_top_level_declarations() {
        assert_eq!(relax_top_level_declarations("let a = 1"), "var a = 1");
        assert_eq!(
            relax_top_level_declarations("const b = 2; let c = 3"),
            "var   b = 2; var c = 3"
        );
        assert_eq!(
            relax_top_level_declarations("function f() { let x = 1; return x }"),
            "function f() { let x = 1; return x }"
        );
        assert_eq!(
            relax_top_level_declarations("for (let i = 0; i < 3; i++) {}"),
            "for (let i = 0; i < 3; i++) {}"
        );
        assert_eq!(
            relax_top_level_declarations("const { a, b } = obj"),
            "var   { a, b } = obj"
        );
        assert_eq!(relax_top_level_declarations("'let x = 1'"), "'let x = 1'");
        assert_eq!(relax_top_level_declarations("let = 5"), "let = 5");
        assert_eq!(relax_top_level_declarations("x = 1\nconst y = 2"), "x = 1\nvar   y = 2");
    }

    #[test]
    fn guards_lines_that_start_with_brackets() {
        assert_eq!(
            guard_line_starts("await f({ a: 1 })\n(await g()).x"),
            "await f({ a: 1 });\n(await g()).x"
        );
        assert_eq!(
            guard_line_starts("const a = b\n[1, 2].map(x => x)"),
            "const a = b;\n[1, 2].map(x => x)"
        );
        assert_eq!(guard_line_starts("x // note\n(y)"), "x; // note\n(y)");
        // Not between continued expressions, inside brackets, or after keywords...
        assert_eq!(guard_line_starts("foo(\n  (1)\n)"), "foo(\n  (1)\n)");
        assert_eq!(guard_line_starts("const a = b +\n(c)"), "const a = b +\n(c)");
        assert_eq!(guard_line_starts("await\n(x)"), "await\n(x)");
        assert_eq!(guard_line_starts("a; (b)"), "a; (b)");
        assert_eq!(guard_line_starts("f()\n.then(x)"), "f()\n.then(x)");
        // ...or after a control statement's condition, which the next line's statement belongs to.
        assert_eq!(
            guard_line_starts("if (false)\n  (ran = true)"),
            "if (false)\n  (ran = true)"
        );
        assert_eq!(
            guard_line_starts("while (next())\n  [a, b] = [b, a]"),
            "while (next())\n  [a, b] = [b, a]"
        );
        assert_eq!(
            guard_line_starts("for await (const x of xs)\n  (seen.push(x))"),
            "for await (const x of xs)\n  (seen.push(x))"
        );
        assert_eq!(guard_line_starts("if (a) f(b)\n(c)"), "if (a) f(b);\n(c)");
    }

    #[test]
    fn chain_before_cursor() {
        assert_eq!(chain_before("await Books.whe", 15), "Books.whe");
        assert_eq!(chain_before("x = db.", 7), "db.");
        assert_eq!(chain_before("", 0), "");
    }
}
