//! LaTeX math as a terminal can show it: Unicode on a line, as `α²` for
//! `\alpha^2`.
//!
//! What is read: letters and symbols by name, `^` and `_` (as Unicode's
//! small letters and digits when it has them all, else as `^(…)`),
//! `\frac`, `\sqrt`, `\binom`, accents, fonts such as `\mathbb`, names of
//! functions, `\text`, `\left` and `\right`, and the rows of `aligned`,
//! `cases` and the like: on lines of their own in a formula that is one
//! of them, else on one line. A command not known is shown as written.
//! What can't be read, as a matrix or a brace not closed, gives nothing:
//! it is then shown as written.

use unicode_width::UnicodeWidthStr;

/// `src`, a formula in a line, on one line.
pub fn inline(src: &str) -> Option<String> {
    let rows = Reader { rest: src }.rows(Until::End)?;
    match rows.as_slice() {
        [row] => Some(tidy(&row.join(" "))),
        _ => None,
    }
}

/// `src`, a formula on lines of its own, as the lines to show.
pub fn display(src: &str) -> Option<Vec<String>> {
    let src = src.trim();
    // A formula that ends with an environment of rows shows them as
    // lines, and what comes before it on the first.
    if let Some(at) = src.find("\\begin{")
        && let Some(before) = inline(&src[..at])
        && let Some((rows, kind)) = environment(&src[at..])
    {
        let before = match before.is_empty() {
            true => before,
            false => before + " ",
        };
        let pad = " ".repeat(before.width());
        let lines = lines(&rows, kind).into_iter().enumerate();
        let lines = lines.map(|(k, line)| match k {
            0 => format!("{before}{line}"),
            _ => format!("{pad}{line}"),
        });
        return Some(lines.collect());
    }
    let rows = Reader { rest: src }.rows(Until::End)?;
    Some(lines(&rows, Kind::Aligned))
}

/// The rows of `src` if it is one environment of rows, and their kind.
fn environment(src: &str) -> Option<(Vec<Vec<String>>, Kind)> {
    let mut reader = Reader { rest: src };
    reader.eat("\\begin{").then_some(())?;
    let name = reader.until('}')?;
    let kind = kind(name).filter(|k| *k != Kind::Matrix)?;
    let rows = reader.rows(Until::Env(name))?;
    reader.rest.trim().is_empty().then_some((rows, kind))
}

/// What an environment's rows are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Equations, lined up at their `&`.
    Aligned,
    /// The cases of a definition, after a brace.
    Cases,
    /// Not read: shown as written.
    Matrix,
}

fn kind(name: &str) -> Option<Kind> {
    let name = name.trim_end_matches('*');
    Some(match name {
        "aligned" | "align" | "alignat" | "alignedat" | "gather" | "gathered" | "split"
        | "equation" | "eqnarray" | "multline" | "flalign" => Kind::Aligned,
        "cases" | "dcases" | "rcases" => Kind::Cases,
        "matrix" | "pmatrix" | "bmatrix" | "Bmatrix" | "vmatrix" | "Vmatrix" | "smallmatrix"
        | "array" | "subarray" | "tabular" => Kind::Matrix,
        _ => return None,
    })
}

/// Rows of cells as lines: the cells of a column as wide as its widest,
/// lined up at the `&` of equations, and the cases after a tall brace.
fn lines(rows: &[Vec<String>], kind: Kind) -> Vec<String> {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| tidy(cell)).collect())
        .filter(|row: &Vec<String>| row.iter().any(|cell| !cell.is_empty()))
        .collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let wide: Vec<usize> = (0..cols)
        .map(|k| {
            rows.iter()
                .filter_map(|row| row.get(k))
                .map(|c| c.width())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let last = rows.len().saturating_sub(1);
    let mut out = Vec::new();
    for (y, row) in rows.iter().enumerate() {
        let mut line = String::new();
        if kind == Kind::Cases {
            let brace = match (last, y) {
                (0, _) => "{",
                (_, 0) => "⎧",
                (_, y) if y == last => "⎩",
                (_, y) if y == last / 2 => "⎨",
                _ => "⎪",
            };
            line.push_str(brace);
            line.push(' ');
        }
        for (k, cell) in row.iter().enumerate() {
            let pad = " ".repeat(wide[k] - cell.width());
            let more = k + 1 < row.len();
            match kind {
                // `a &= b & c &= d`: what is left of each `&` to the right.
                Kind::Aligned if k % 2 == 0 && more => {
                    line.push_str(&pad);
                    line.push_str(cell);
                    line.push(' ');
                }
                Kind::Aligned if more => {
                    line.push_str(cell);
                    line.push_str(&pad);
                    line.push_str("    ");
                }
                _ => {
                    line.push_str(cell);
                    if more {
                        line.push_str(&pad);
                        line.push_str("  ");
                    }
                }
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

/// Where reading stops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until<'a> {
    /// The end of the formula.
    End,
    /// The `}` of a group.
    Brace,
    /// The `]` of an argument that may be left out.
    Bracket,
    /// The `\end` of an environment.
    Env(&'a str),
}

struct Reader<'a> {
    /// What is not read yet.
    rest: &'a str,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn eat(&mut self, text: &str) -> bool {
        match self.rest.strip_prefix(text) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    /// The text up to `end`, and past it.
    fn until(&mut self, end: char) -> Option<&'a str> {
        let at = self.rest.find(end)?;
        let text = &self.rest[..at];
        self.rest = &self.rest[at + end.len_utf8()..];
        Some(text)
    }

    /// Reads up to `until`, as rows split at `\\`, of cells split at `&`.
    fn rows(&mut self, until: Until) -> Option<Vec<Vec<String>>> {
        let mut rows = vec![vec![String::new()]];
        // After the name of a function a word is set apart from it.
        let mut word = false;
        loop {
            let cell = rows.last_mut()?.last_mut()?;
            match self.peek() {
                None => return (until == Until::End).then_some(rows),
                Some('}') => {
                    self.bump();
                    return (until == Until::Brace).then_some(rows);
                }
                Some(']') if until == Until::Bracket => {
                    self.bump();
                    return Some(rows);
                }
                Some('&') => {
                    self.bump();
                    rows.last_mut()?.push(String::new());
                }
                Some(c) if c.is_whitespace() => {
                    self.bump();
                    cell.push(' ');
                    word = false;
                }
                Some('\\') if self.eat("\\\\") => {
                    // A row's end may say how much room comes after it.
                    if self.rest.trim_start().starts_with('[') {
                        self.rest = self.rest.trim_start();
                        self.until(']')?;
                    }
                    rows.push(vec![String::new()]);
                }
                Some('\\') if self.eat("\\end{") => {
                    let name = self.until('}')?;
                    return (until == Until::Env(name)).then_some(rows);
                }
                Some(_) => {
                    let (text, is_word) = self.atom()?;
                    if word && text.starts_with(char::is_alphanumeric) {
                        cell.push(' ');
                    }
                    cell.push_str(&text);
                    word = is_word;
                }
            }
        }
    }

    /// What is up to `until`, on one line.
    fn group(&mut self, until: Until) -> Option<String> {
        let rows = self.rows(until)?;
        let rows: Vec<String> = rows.iter().map(|row| row.join(" ")).collect();
        Some(tidy(&rows.join("; ")))
    }

    /// One thing and its scripts, and whether it is a function's name.
    fn atom(&mut self) -> Option<(String, bool)> {
        let (mut text, word) = self.base()?;
        loop {
            let before = self.rest;
            self.rest = self.rest.trim_start();
            let mark = match self.peek() {
                Some(c @ ('^' | '_')) => c,
                _ => {
                    self.rest = before;
                    return Some((text, word));
                }
            };
            self.bump();
            let script = self.arg()?;
            text.push_str(&scripted(&script, mark));
        }
    }

    /// A thing that scripts may come after.
    fn base(&mut self) -> Option<(String, bool)> {
        let c = self.peek()?;
        // Scripts with nothing before them, as `^{14}C`.
        if matches!(c, '^' | '_') {
            return Some((String::new(), false));
        }
        self.bump();
        let text = match c {
            '{' => self.group(Until::Brace)?,
            '\\' => return self.command(),
            '\'' => "′".into(),
            '~' => " ".into(),
            c => c.to_string(),
        };
        Some((text, false))
    }

    /// An argument: a group, a command, or one character.
    fn arg(&mut self) -> Option<String> {
        self.rest = self.rest.trim_start();
        match self.peek()? {
            '{' => {
                self.bump();
                self.group(Until::Brace)
            }
            '}' | '&' | '^' | '_' => None,
            _ => self.base().map(|(text, _)| text),
        }
    }

    /// The text of an argument as it is written, as `\text{…}`'s.
    fn raw(&mut self) -> Option<&'a str> {
        self.rest = self.rest.trim_start();
        if !self.eat("{") {
            let c = self.peek()?;
            let (text, rest) = self.rest.split_at(c.len_utf8());
            self.rest = rest;
            return Some(text);
        }
        let mut depth = 0;
        for (at, c) in self.rest.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    let text = &self.rest[..at];
                    self.rest = &self.rest[at + 1..];
                    return Some(text);
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        None
    }

    /// A command, after its `\`.
    fn command(&mut self) -> Option<(String, bool)> {
        let letters = self.rest.len()
            - self
                .rest
                .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                .len();
        let len = match letters {
            0 => self.peek()?.len_utf8(),
            n => n,
        };
        let (name, rest) = self.rest.split_at(len);
        self.rest = rest;
        if let Some(text) = symbol(name) {
            return Some((text.into(), false));
        }
        if FUNCTIONS.contains(&name) {
            return Some((name.into(), true));
        }
        let text = match name {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let (a, b) = (self.arg()?, self.arg()?);
                format!("{}/{}", parens(&a), parens(&b))
            }
            "sqrt" => {
                let before = self.rest;
                self.rest = self.rest.trim_start();
                let index = match self.eat("[") {
                    true => Some(self.group(Until::Bracket)?),
                    false => {
                        self.rest = before;
                        None
                    }
                };
                root(index.as_deref(), &self.arg()?)
            }
            "binom" | "dbinom" | "tbinom" => {
                let (n, k) = (self.arg()?, self.arg()?);
                format!("({n} choose {k})")
            }
            "text" | "textrm" | "textit" | "textbf" | "textsf" | "texttt" | "textnormal"
            | "mbox" | "emph" => self.raw()?.into(),
            "operatorname" => {
                self.eat("*");
                return Some((self.arg()?, true));
            }
            "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathnormal" | "boldsymbol"
            | "bm" | "pmb" => self.arg()?,
            "mathbb" | "Bbb" => self.arg()?.chars().map(double_struck).collect(),
            "mathcal" | "mathscr" => self.arg()?.chars().map(script).collect(),
            "mathfrak" => self.arg()?.chars().map(fraktur).collect(),
            "overline" | "bar" | "underline" => {
                let mark = if name == "underline" {
                    '\u{332}'
                } else {
                    '\u{305}'
                };
                self.arg()?.chars().flat_map(|c| [c, mark]).collect()
            }
            "hat" | "widehat" | "vec" | "overrightarrow" | "dot" | "ddot" | "tilde"
            | "widetilde" | "check" | "acute" | "grave" | "breve" => {
                let mut text = self.arg()?;
                text.push(accent(name));
                text
            }
            "not" => {
                let (text, _) = self.atom()?;
                match text.as_str() {
                    "=" => "≠".into(),
                    "∈" => "∉".into(),
                    "∃" => "∄".into(),
                    _ => format!("{text}\u{338}"),
                }
            }
            "overset" | "stackrel" | "underset" => {
                let (over, base) = (self.arg()?, self.arg()?);
                let mark = if name == "underset" { '_' } else { '^' };
                format!("{base}{}", scripted(&over, mark))
            }
            "pmod" => format!(" (mod {})", self.arg()?),
            "bmod" | "mod" => " mod ".into(),
            "tag" => format!("  ({})", self.raw()?),
            "label" | "color" => {
                self.raw()?;
                String::new()
            }
            "textcolor" | "colorbox" => {
                self.raw()?;
                self.arg()?
            }
            // Sizes of delimiters, and the delimiter that is none.
            "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
            | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" | "middle" => {
                self.rest = self.rest.trim_start();
                self.eat(".");
                String::new()
            }
            "displaystyle" | "textstyle" | "scriptstyle" | "limits" | "nolimits" | "nonumber"
            | "notag" | "!" => String::new(),
            "begin" => {
                self.rest = self.rest.trim_start();
                if !self.eat("{") {
                    return None;
                }
                let name = self.until('}')?;
                let kind = kind(name).filter(|k| *k != Kind::Matrix)?;
                let rows = self.rows(Until::Env(name))?;
                let apart = if kind == Kind::Cases { ", " } else { " " };
                let rows: Vec<String> = rows.iter().map(|row| tidy(&row.join(apart))).collect();
                let rows = rows.join("; ");
                match kind {
                    Kind::Cases => format!("{{{rows}}}"),
                    _ => rows,
                }
            }
            // As written, and its argument if it has one.
            _ => match self.rest.starts_with('{') {
                true => format!("\\{name}{{{}}}", self.raw()?),
                false => format!("\\{name}"),
            },
        };
        Some((text, false))
    }
}

/// `text` as a superscript (`mark` `^`) or a subscript (`_`): in Unicode's
/// small characters if it has them all, else after the mark.
fn scripted(text: &str, mark: char) -> String {
    let text = text.trim();
    let small = |c: char| match mark {
        '^' => up(c),
        _ => down(c),
    };
    let chars = text.chars().filter(|c| !c.is_whitespace());
    if let Some(small) = chars.map(small).collect::<Option<String>>()
        && !small.is_empty()
    {
        return small;
    }
    match text.chars().count() {
        1 => format!("{mark}{text}"),
        _ => format!("{mark}({text})"),
    }
}

/// `text` as the top or bottom of a fraction: in brackets if more than
/// one thing is in it.
fn parens(text: &str) -> String {
    let mut depth = 0i32;
    let apart = text.chars().any(|c| {
        match c {
            '(' | '[' | '{' | '⟨' => depth += 1,
            ')' | ']' | '}' | '⟩' => depth -= 1,
            _ => {}
        }
        depth == 0 && (c.is_whitespace() || "+-−=<>±∓·×÷/≤≥≠≈∼≡→,;:∈∪∩∧∨".contains(c))
    });
    match apart {
        true => format!("({text})"),
        false => text.to_string(),
    }
}

/// A root of `text`: a square root, or the `index`th.
fn root(index: Option<&str>, text: &str) -> String {
    let sign = match index.map(str::trim) {
        None | Some("" | "2") => "√".to_string(),
        Some("3") => "∛".into(),
        Some("4") => "∜".into(),
        Some(n) => format!("{}√", scripted(n, '^')),
    };
    let one = text.chars().all(|c| c.is_ascii_digit() || c == '.')
        || text.chars().filter(|c| !is_mark(*c)).count() == 1;
    match one {
        true => format!("{sign}{text}"),
        false => format!("{sign}({text})"),
    }
}

/// Whether `c` goes on the character before it.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{20d0}'..='\u{20ff}')
}

fn accent(name: &str) -> char {
    match name {
        "hat" | "widehat" => '\u{302}',
        "vec" | "overrightarrow" => '\u{20d7}',
        "dot" => '\u{307}',
        "ddot" => '\u{308}',
        "tilde" | "widetilde" => '\u{303}',
        "check" => '\u{30c}',
        "acute" => '\u{301}',
        "grave" => '\u{300}',
        _ => '\u{306}',
    }
}

/// `text` with no runs of spaces, nor spaces inside brackets or before
/// a comma.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let space = out.ends_with(' ') || out.is_empty() || out.ends_with(['(', '[', '{', '⟨']);
        match c {
            ' ' if space => {}
            ')' | ']' | '}' | '⟩' | ',' | ';' if out.ends_with(' ') => {
                out.pop();
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.trim_end().to_string()
}

/// Names of functions, shown as they are.
const FUNCTIONS: [&str; 33] = [
    "arccos", "arcsin", "arctan", "arg", "cos", "cosh", "cot", "coth", "csc", "deg", "det", "dim",
    "exp", "gcd", "hom", "inf", "ker", "lcm", "lg", "lim", "liminf", "limsup", "ln", "log", "max",
    "min", "Pr", "sec", "sin", "sinh", "sup", "tan", "tanh",
];

/// What a command that is a symbol shows.
fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "odot" => "⊙",
        "cap" => "∩",
        "cup" => "∪",
        "setminus" => "∖",
        "wedge" | "land" => "∧",
        "vee" | "lor" => "∨",
        "neg" | "lnot" => "¬",
        "sqcup" => "⊔",
        "sqcap" => "⊓",
        "uplus" => "⊎",
        "dagger" => "†",
        "ddagger" => "‡",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "leqslant" => "⩽",
        "geqslant" => "⩾",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "equiv" => "≡",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "lesssim" => "≲",
        "gtrsim" => "≳",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "⪯",
        "succeq" => "⪰",
        "doteq" => "≐",
        "asymp" => "≍",
        "coloneqq" => "≔",
        "triangleq" => "≜",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "subsetneq" => "⊊",
        "supsetneq" => "⊋",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        "nmid" => "∤",
        "models" => "⊨",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "to" | "rightarrow" => "→",
        "gets" | "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "implies" | "Longrightarrow" => "⟹",
        "impliedby" | "Longleftarrow" => "⟸",
        "iff" | "Longleftrightarrow" => "⟺",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "mapsto" => "↦",
        "longmapsto" => "⟼",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "Uparrow" => "⇑",
        "Downarrow" => "⇓",
        "updownarrow" => "↕",
        "hookrightarrow" => "↪",
        "hookleftarrow" => "↩",
        "nearrow" => "↗",
        "searrow" => "↘",
        "rightleftharpoons" => "⇌",
        "rightharpoonup" => "⇀",
        "leadsto" => "⇝",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "bigvee" => "⋁",
        "bigwedge" => "⋀",
        "bigsqcup" => "⨆",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "emptyset" | "varnothing" => "∅",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "wp" => "℘",
        "imath" => "ı",
        "jmath" => "ȷ",
        "angle" => "∠",
        "triangle" => "△",
        "square" | "Box" => "□",
        "diamond" => "⋄",
        "prime" => "′",
        "degree" => "°",
        "top" => "⊤",
        "bot" => "⊥",
        "therefore" => "∴",
        "because" => "∵",
        "complement" => "∁",
        "checkmark" => "✓",
        "blacksquare" => "■",
        "qed" => "∎",
        "lozenge" => "◊",
        "blacklozenge" => "⧫",
        "Diamond" => "◇",
        "bigcirc" => "◯",
        "bigstar" => "★",
        "triangleleft" => "◁",
        "triangleright" => "▷",
        "triangledown" | "bigtriangledown" => "▽",
        "vartriangle" | "bigtriangleup" => "△",
        "blacktriangle" => "▲",
        "blacktriangledown" => "▼",
        "blacktriangleleft" => "◀",
        "blacktriangleright" => "▶",
        "lhd" => "⊲",
        "rhd" => "⊳",
        "unlhd" => "⊴",
        "unrhd" => "⊵",
        "spadesuit" => "♠",
        "heartsuit" => "♡",
        "diamondsuit" => "♢",
        "clubsuit" => "♣",
        "flat" => "♭",
        "natural" => "♮",
        "sharp" => "♯",
        "surd" => "√",
        "measuredangle" => "∡",
        "mho" => "℧",
        "eth" => "ð",
        "hslash" => "ℏ",
        "beth" => "ℶ",
        "gimel" => "ℷ",
        "varkappa" => "ϰ",
        "digamma" => "ϝ",
        "S" => "§",
        "P" => "¶",
        "dag" => "†",
        "ddag" => "‡",
        "copyright" => "©",
        "pounds" => "£",
        "colon" => ":",
        "cdotp" => "·",
        "intercal" => "⊺",
        "amalg" => "⨿",
        "oslash" => "⊘",
        "boxplus" => "⊞",
        "boxminus" => "⊟",
        "boxtimes" => "⊠",
        "boxdot" => "⊡",
        "ltimes" => "⋉",
        "rtimes" => "⋊",
        "bowtie" | "Join" => "⋈",
        "curlyvee" => "⋎",
        "curlywedge" => "⋏",
        "smile" => "⌣",
        "frown" => "⌢",
        "nleq" => "≰",
        "ngeq" => "≱",
        "nless" => "≮",
        "ngtr" => "≯",
        "nsubseteq" => "⊈",
        "nsupseteq" => "⊉",
        "nsim" => "≁",
        "ncong" => "≇",
        "nparallel" => "∦",
        "nvdash" => "⊬",
        "nvDash" => "⊭",
        "notni" => "∌",
        "owns" => "∋",
        "leqq" => "≦",
        "geqq" => "≧",
        "lneq" => "⪇",
        "gneq" => "⪈",
        "lll" => "⋘",
        "ggg" => "⋙",
        "lessgtr" => "≶",
        "gtrless" => "≷",
        "precsim" => "≾",
        "succsim" => "≿",
        "eqsim" => "≂",
        "backsim" => "∽",
        "approxeq" => "≊",
        "bumpeq" => "≏",
        "Bumpeq" => "≎",
        "circeq" => "≗",
        "fallingdotseq" => "≒",
        "risingdotseq" => "≓",
        "eqqcolon" => "≕",
        "Vdash" => "⊩",
        "vDash" => "⊨",
        "sqsubset" => "⊏",
        "sqsupset" => "⊐",
        "sqsubseteq" => "⊑",
        "sqsupseteq" => "⊒",
        "Subset" => "⋐",
        "Supset" => "⋑",
        "subsetneqq" => "⫋",
        "supsetneqq" => "⫌",
        "pitchfork" => "⋔",
        "between" => "≬",
        "multimap" => "⊸",
        "nrightarrow" => "↛",
        "nleftarrow" => "↚",
        "nRightarrow" => "⇏",
        "nLeftarrow" => "⇍",
        "nLeftrightarrow" => "⇎",
        "Updownarrow" => "⇕",
        "leftharpoonup" => "↼",
        "leftharpoondown" => "↽",
        "rightharpoondown" => "⇁",
        "upharpoonright" | "restriction" => "↾",
        "twoheadrightarrow" => "↠",
        "twoheadleftarrow" => "↞",
        "rightarrowtail" => "↣",
        "leftarrowtail" => "↢",
        "rightsquigarrow" => "⇝",
        "curvearrowright" => "↷",
        "curvearrowleft" => "↶",
        "circlearrowright" => "↻",
        "circlearrowleft" => "↺",
        "leftrightarrows" => "⇆",
        "rightleftarrows" => "⇄",
        "Lleftarrow" => "⇚",
        "Rrightarrow" => "⇛",
        "llbracket" => "⟦",
        "rrbracket" => "⟧",
        "dotsm" | "dotsi" | "dotso" => "…",
        "cdots" => "⋯",
        "ldots" | "dots" | "dotsc" | "dotsb" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" | "|" => "‖",
        "lbrace" | "{" => "{",
        "rbrace" | "}" => "}",
        "backslash" => "\\",
        "%" => "%",
        "$" => "$",
        "&" => "&",
        "#" => "#",
        "_" => "_",
        "," | ":" | ";" | ">" | " " | "quad" | "qquad" | "enspace" | "thinspace" => " ",
        _ => return None,
    })
}

/// `c` as a superscript, if Unicode has it.
fn up(c: char) -> Option<char> {
    const FROM: &str = "0123456789+-−=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVWαβγδεθιφχ′∘*";
    const TO: &str = "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻᴬᴮᴰᴱᴳᴴᴵᴶᴷᴸᴹᴺᴼᴾᴿᵀᵁⱽᵂᵅᵝᵞᵟᵋᶿᶥᵠᵡ′°*";
    FROM.chars()
        .position(|x| x == c)
        .and_then(|k| TO.chars().nth(k))
}

/// `c` as a subscript, if Unicode has it.
fn down(c: char) -> Option<char> {
    const FROM: &str = "0123456789+-−=()aehijklmnoprstuvxβγρφχ,";
    const TO: &str = "₀₁₂₃₄₅₆₇₈₉₊₋₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓᵦᵧᵨᵩᵪ,";
    FROM.chars()
        .position(|x| x == c)
        .and_then(|k| TO.chars().nth(k))
}

/// The letter `c` of `\mathbb`, or `c`.
fn double_struck(c: char) -> char {
    let from = |base: u32, k: u8| char::from_u32(base + k as u32).unwrap_or(c);
    match c {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        'A'..='Z' => from(0x1d538, c as u8 - b'A'),
        'a'..='z' => from(0x1d552, c as u8 - b'a'),
        '0'..='9' => from(0x1d7d8, c as u8 - b'0'),
        _ => c,
    }
}

/// The letter `c` of `\mathcal`, or `c`.
fn script(c: char) -> char {
    let from = |base: u32, k: u8| char::from_u32(base + k as u32).unwrap_or(c);
    match c {
        'B' => 'ℬ',
        'E' => 'ℰ',
        'F' => 'ℱ',
        'H' => 'ℋ',
        'I' => 'ℐ',
        'L' => 'ℒ',
        'M' => 'ℳ',
        'R' => 'ℛ',
        'e' => 'ℯ',
        'g' => 'ℊ',
        'o' => 'ℴ',
        'A'..='Z' => from(0x1d49c, c as u8 - b'A'),
        'a'..='z' => from(0x1d4b6, c as u8 - b'a'),
        _ => c,
    }
}

/// The letter `c` of `\mathfrak`, or `c`.
fn fraktur(c: char) -> char {
    let from = |base: u32, k: u8| char::from_u32(base + k as u32).unwrap_or(c);
    match c {
        'C' => 'ℭ',
        'H' => 'ℌ',
        'I' => 'ℑ',
        'R' => 'ℜ',
        'Z' => 'ℨ',
        'A'..='Z' => from(0x1d504, c as u8 - b'A'),
        'a'..='z' => from(0x1d51e, c as u8 - b'a'),
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(src: &str) -> String {
        inline(src).unwrap_or_else(|| panic!("{src:?} not read"))
    }

    #[test]
    fn names_become_symbols_and_scripts_small_characters() {
        assert_eq!(one(r"\alpha + \beta \le \pi"), "α + β ≤ π");
        assert_eq!(one("x^2 + a_i"), "x² + aᵢ");
        assert_eq!(one(r"\sum_{i=1}^{n} x_i^2"), "∑ᵢ₌₁ⁿ xᵢ²");
        assert_eq!(one(r"f: \mathbb{R} \to \mathbb{R}"), "f: ℝ → ℝ");
        assert_eq!(one(r"\lim_{x \to \infty} f'(x)"), "lim_(x → ∞) f′(x)");
        assert_eq!(one(r"\mathcal{O}(n \log n)"), "𝒪(n log n)");
        assert_eq!(one(r"A^T A^{-1} e^{i\pi}"), "Aᵀ A⁻¹ e^(iπ)");
        assert_eq!(one(r"x_{\text{max}} \neq x^q"), "xₘₐₓ ≠ x^q");
        assert_eq!(one(r"90^\circ"), "90°");
        assert_eq!(one(r"\blacksquare \qed \nleq \colon"), "■ ∎ ≰ :");
    }

    #[test]
    fn fractions_and_roots_are_read_on_a_line() {
        assert_eq!(one(r"\frac{1}{2}"), "1/2");
        assert_eq!(one(r"\frac{a+b}{2}"), "(a+b)/2");
        assert_eq!(one(r"\frac{n(n+1)}{2}"), "n(n+1)/2");
        assert_eq!(one(r"\frac12 \dfrac{\pi}{4}"), "1/2 π/4");
        assert_eq!(
            one(r"\sqrt{x}, \sqrt{x+1}, \sqrt[3]{8}, \sqrt[n]{y}"),
            "√x, √(x+1), ∛8, ⁿ√y"
        );
        assert_eq!(
            one(r"x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}"),
            "x = (-b ± √(b² - 4ac))/2a"
        );
        assert_eq!(one(r"\binom{n}{k}"), "(n choose k)");
    }

    #[test]
    fn names_of_functions_text_and_accents() {
        assert_eq!(one(r"\sin\theta + \cos x"), "sin θ + cos x");
        assert_eq!(one(r"\operatorname{tr}(A)"), "tr(A)");
        assert_eq!(one(r"\text{if } x > 0"), "if x > 0");
        assert_eq!(
            one(r"\hat{x}, \vec{v}, \overline{AB}"),
            "x\u{302}, v\u{20d7}, A\u{305}B\u{305}"
        );
        assert_eq!(
            one(r"\left( \frac{a}{b} \right) \left. x \right|"),
            "(a/b) x |"
        );
        assert_eq!(one(r"a \not= b, x \not\in S"), "a ≠ b, x ∉ S");
        assert_eq!(one(r"a \equiv b \pmod{n}"), "a ≡ b (mod n)");
        assert_eq!(one(r"\{1, 2\}"), "{1, 2}");
    }

    #[test]
    fn what_is_not_known_is_shown_as_written() {
        assert_eq!(one(r"\foo{x} + \bar1"), "\\foo{x} + 1\u{305}");
        assert_eq!(one(r"\notacommand"), r"\notacommand");
        assert_eq!(inline(r"\frac{1}{2"), None);
        assert_eq!(inline(r"a}"), None);
        assert_eq!(
            inline(r"\begin{pmatrix} 1 & 0 \\ 0 & 1 \end{pmatrix}"),
            None
        );
        assert_eq!(inline(r"x^"), None);
    }

    #[test]
    fn every_small_character_is_for_one() {
        for (from, to) in [
            (
                "0123456789+-−=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVWαβγδεθιφχ′∘*",
                up as fn(char) -> Option<char>,
            ),
            ("0123456789+-−=()aehijklmnoprstuvxβγρφχ,", down),
        ] {
            let small: Option<String> = from.chars().map(to).collect();
            assert_eq!(small.map(|s| s.chars().count()), Some(from.chars().count()));
        }
        assert_eq!(up('q'), None);
        assert_eq!(down('y'), None);
    }

    #[test]
    fn rows_are_lines_lined_up() {
        let src = r"\begin{aligned} f(x) &= (x+1)^2 \\ &= x^2 + 2x + 1 \end{aligned}";
        assert_eq!(
            display(src).unwrap(),
            ["f(x) = (x+1)²", "     = x² + 2x + 1"]
        );
        let src = r"|x| = \begin{cases} x & x \ge 0 \\ -x & \text{otherwise} \end{cases}";
        assert_eq!(
            display(src).unwrap(),
            ["|x| = ⎧ x   x ≥ 0", "      ⎩ -x  otherwise"]
        );
        // Inside more, rows are on a line.
        let src = r"\left. \begin{cases} 1 & a \\ 2 & b \end{cases} \right\} c";
        assert_eq!(display(src).unwrap(), ["{1, a; 2, b}} c"]);
        let src = r"\begin{cases} 1 & n = 0 \\ n \cdot f(n-1) & n > 0 \end{cases}";
        assert_eq!(
            display(src).unwrap(),
            ["⎧ 1           n = 0", "⎩ n · f(n-1)  n > 0"]
        );
        assert_eq!(display("E = mc^2").unwrap(), ["E = mc²"]);
        assert_eq!(display(r"a \\ b").unwrap(), ["a", "b"]);
        assert_eq!(display(r"\begin{bmatrix} 1 \end{bmatrix}"), None);
    }
}
