//! tiny thompson-NFA regex for find-in-scrollback: literals, `.`, classes
//! (`[a-z0-9]`, `[^…]`), `\d \w \s` and their negations, `* + ?`, alternation
//! `|`, non-capturing groups `(…)`, and `^ $` anchored to the logical line.
//! matching folds case like the plain find unless compiled case-sensitive. hand-
//! rolled like the rest of termie's codecs — a regex crate would be the
//! project's largest dependency, bought for one search box

use std::collections::VecDeque;

#[derive(Clone)]
enum Inst {
    Char(char),
    Any,
    Class { neg: bool, items: Vec<ClassItem> },
    /// try `a` first (priority), then `b`
    Split(usize, usize),
    Jmp(usize),
    Start,
    End,
    Match,
}

// A shorthand can be negated independently of the surrounding class:
// [^\W_] is a word character other than underscore.
#[derive(Clone, Copy)]
enum ClassItem {
    Literal(char),
    Range(char, char),
    Digit { neg: bool },
    Word { neg: bool },
    Space { neg: bool },
}

impl ClassItem {
    fn escape(c: char, case: bool) -> Self {
        match c {
            'd' | 'D' => Self::Digit { neg: c == 'D' },
            'w' | 'W' => Self::Word { neg: c == 'W' },
            's' | 'S' => Self::Space { neg: c == 'S' },
            other => Self::Literal(norm(case, other)),
        }
    }

    fn matches(self, c: char) -> bool {
        match self {
            Self::Literal(want) => c == want,
            Self::Range(lo, hi) => (lo..=hi).contains(&c),
            Self::Digit { neg } => c.is_ascii_digit() != neg,
            Self::Word { neg } => (c.is_ascii_alphanumeric() || c == '_') != neg,
            Self::Space { neg } => matches!(c, ' ' | '\t') != neg,
        }
    }
}

pub struct Regex {
    prog: Vec<Inst>,
    case: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct RegexMatches {
    pub matches: Vec<(usize, usize)>,
    pub truncated: bool,
    pub budget_exhausted: bool,
}

/// one-to-one case folding, identical to the plain find's
pub fn fold(c: char) -> char {
    if c.is_ascii() { c.to_ascii_lowercase() } else { c.to_lowercase().next().unwrap_or(c) }
}

fn norm(case: bool, c: char) -> char {
    if case { c } else { crate::regex::fold(c) }
}

struct Parser {
    pat: Vec<char>,
    pos: usize,
    prog: Vec<Inst>,
    case: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.pat.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    /// emit a placeholder and return its index for later patching
    fn hole(&mut self) -> usize {
        self.prog.push(Inst::Jmp(usize::MAX));
        self.prog.len() - 1
    }

    fn patch(&mut self, at: usize, inst: Inst) {
        self.prog[at] = inst;
    }

    /// alternation: concat ('|' alt)?, right-nested so each split is placed
    /// only once its first branch is known to be followed by '|'
    fn alt(&mut self) -> Option<()> {
        let start = self.prog.len();
        self.concat()?;
        if self.peek() != Some('|') {
            return Some(());
        }
        self.bump();
        self.prog.insert(start, Inst::Jmp(usize::MAX));
        Self::shift(&mut self.prog, start, 1);
        let skip = self.hole();
        self.patch(start, Inst::Split(start + 1, self.prog.len()));
        self.alt()?;
        let end = self.prog.len();
        self.patch(skip, Inst::Jmp(end));
        Some(())
    }

    /// concatenation: repeat*
    fn concat(&mut self) -> Option<()> {
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            self.repeat()?;
        }
        Some(())
    }

    /// one atom with an optional * + ? suffix
    fn repeat(&mut self) -> Option<()> {
        let start = self.prog.len();
        // a repeat may need a split BEFORE the atom; reserve the slot lazily
        // by emitting the atom first and rotating when needed
        self.atom()?;
        match self.peek() {
            Some('*') => {
                self.bump();
                // split(atom, out) before the atom, jmp back after it
                self.prog.insert(start, Inst::Jmp(usize::MAX));
                Self::shift(&mut self.prog, start, 1);
                let after = self.prog.len() + 1;
                self.patch(start, Inst::Split(start + 1, after));
                self.prog.push(Inst::Jmp(start));
            }
            Some('+') => {
                self.bump();
                // jmp back via a split: one more round or fall through
                let after = self.prog.len() + 1;
                self.prog.push(Inst::Split(start, after));
            }
            Some('?') => {
                self.bump();
                self.prog.insert(start, Inst::Jmp(usize::MAX));
                Self::shift(&mut self.prog, start, 1);
                let after = self.prog.len();
                self.patch(start, Inst::Split(start + 1, after));
            }
            _ => {}
        }
        Some(())
    }

    /// fix absolute targets after inserting `by` slots at `at`. code that
    /// moved (now past `at`) follows its targets; code before `at` that aimed
    /// at `at` keeps aiming there, at the newly inserted instruction
    fn shift(prog: &mut [Inst], at: usize, by: usize) {
        for (i, inst) in prog.iter_mut().enumerate() {
            let moved = i > at;
            let fix = |t: &mut usize| {
                if *t != usize::MAX && (*t > at || (moved && *t == at)) {
                    *t += by;
                }
            };
            match inst {
                Inst::Split(a, b) => {
                    fix(a);
                    fix(b);
                }
                Inst::Jmp(t) => fix(t),
                _ => {}
            }
        }
    }

    fn class_item(&mut self) -> Option<ClassItem> {
        Some(match self.bump()? {
            '\\' => ClassItem::escape(self.bump()?, self.case),
            c => ClassItem::Literal(norm(self.case, c)),
        })
    }

    fn atom(&mut self) -> Option<()> {
        match self.bump()? {
            '(' => {
                self.alt()?;
                if self.bump()? != ')' {
                    return None;
                }
            }
            '[' => {
                let mut neg = false;
                let mut items = Vec::new();
                if self.peek() == Some('^') {
                    self.bump();
                    neg = true;
                }
                loop {
                    if self.peek() == Some(']') && !items.is_empty() {
                        self.bump();
                        break;
                    }
                    let item = self.class_item()?;
                    if self.peek() == Some('-') && self.pat.get(self.pos + 1) != Some(&']') {
                        self.bump();
                        let (ClassItem::Literal(lo), ClassItem::Literal(hi)) = (item, self.class_item()?) else {
                            return None; // a set cannot be a range endpoint
                        };
                        items.push(ClassItem::Range(lo, hi));
                    } else {
                        items.push(item);
                    }
                }
                self.prog.push(Inst::Class { neg, items });
            }
            '.' => self.prog.push(Inst::Any),
            '^' => self.prog.push(Inst::Start),
            '$' => self.prog.push(Inst::End),
            '\\' => {
                let inst = match ClassItem::escape(self.bump()?, self.case) {
                    ClassItem::Literal(c) => Inst::Char(c),
                    item => Inst::Class { neg: false, items: vec![item] },
                };
                self.prog.push(inst);
            }
            '*' | '+' | '?' | ')' | '|' | ']' => return None,
            c => self.prog.push(Inst::Char(norm(self.case, c))),
        }
        Some(())
    }
}

impl Regex {
    /// compile a pattern; None when it is malformed
    pub fn compile(pattern: &str, case: bool) -> Option<Regex> {
        if pattern.is_empty() {
            return None;
        }
        let mut p = Parser { pat: pattern.chars().collect(), pos: 0, prog: Vec::new(), case };
        p.alt()?;
        if p.pos != p.pat.len() {
            return None; // trailing garbage (e.g. an unmatched ')')
        }
        p.prog.push(Inst::Match);
        Some(Regex { prog: p.prog, case })
    }

    pub fn case_sensitive(&self) -> bool {
        self.case
    }

    fn hit(&self, inst: &Inst, c: char) -> bool {
        let f = norm(self.case, c);
        match inst {
            Inst::Char(want) => f == *want,
            Inst::Any => true,
            Inst::Class { neg, items } => items.iter().any(|item| item.matches(f)) != *neg,
            _ => false,
        }
    }

    /// epsilon-closure add: follow splits/jumps/anchors, dedupe by pc
    fn add(&self, list: &mut Vec<usize>, seen: &mut [bool], pc: usize, pos: usize, len: usize) {
        if seen[pc] {
            return;
        }
        seen[pc] = true;
        match self.prog[pc] {
            Inst::Split(a, b) => {
                self.add(list, seen, a, pos, len);
                self.add(list, seen, b, pos, len);
            }
            Inst::Jmp(t) => self.add(list, seen, t, pos, len),
            Inst::Start => {
                if pos == 0 {
                    self.add(list, seen, pc + 1, pos, len);
                }
            }
            Inst::End => {
                if pos == len {
                    self.add(list, seen, pc + 1, pos, len);
                }
            }
            _ => list.push(pc),
        }
    }

    pub fn matcher(&self) -> Matcher<'_> {
        Matcher { re: self, current: Vec::new(), next: Vec::new(), seen: vec![false; self.prog.len()] }
    }
}

// One scratch set per scrollback search. Keep both state lists across
// characters, candidate starts and lines, but never retain a line's text.
pub struct Matcher<'a> {
    re: &'a Regex,
    current: Vec<usize>,
    next: Vec<usize>,
    seen: Vec<bool>,
}

impl Matcher<'_> {
    /// longest match starting exactly at `start`, as the end index; a state-set
    /// walk, so pathological patterns can't blow up exponentially
    fn match_at(&mut self, hay: &[char], start: usize, budget: &mut usize) -> Option<usize> {
        let Self { re, current, next, seen } = self;
        current.clear();
        seen.fill(false);
        re.add(current, seen, 0, start, hay.len());
        let mut best = None;
        let mut pos = start;
        loop {
            if current.iter().any(|&pc| matches!(re.prog[pc], Inst::Match)) {
                best = Some(pos);
            }
            if pos == hay.len() || current.is_empty() {
                break;
            }
            *budget = budget.saturating_sub(current.len() + 1);
            if *budget == 0 {
                break;
            }
            next.clear();
            seen.fill(false);
            for &pc in current.iter() {
                if re.hit(&re.prog[pc], hay[pos]) {
                    re.add(next, seen, pc + 1, pos + 1, hay.len());
                }
            }
            pos += 1;
            std::mem::swap(current, next);
        }
        best
    }

    /// all non-overlapping leftmost-longest matches as (start, end) char
    /// indexes within the shared work and result limits
    pub fn find_all(
        &mut self,
        hay: &[char],
        budget: &mut usize,
        limit: usize,
    ) -> RegexMatches {
        let mut out = VecDeque::new();
        let mut truncated = false;
        let mut budget_exhausted = false;
        // fast skip: when the program opens with a literal, only attempt
        // starts on that character
        let first = match self.re.prog.first() {
            Some(Inst::Char(c)) => Some(*c),
            _ => None,
        };
        let mut start = 0;
        while start < hay.len() {
            if *budget == 0 {
                budget_exhausted = true;
                break;
            }
            *budget -= 1;
            if let Some(f) = first
                && norm(self.re.case, hay[start]) != f
            {
                start += 1;
                continue;
            }
            if *budget == 0 {
                budget_exhausted = true;
                break;
            }
            let found = self.match_at(hay, start, budget);
            if *budget == 0 {
                budget_exhausted = true;
                break;
            }
            match found {
                // zero-length matches (a*, ^) are noise in a find box; skip
                Some(end) if end > start => {
                    if limit == 0 {
                        truncated = true;
                        break;
                    }
                    if out.len() == limit {
                        out.pop_front();
                        truncated = true;
                    }
                    out.push_back((start, end));
                    start = end;
                }
                _ => start += 1,
            }
            // A leading Start has an empty closure everywhere else. Charge
            // those failed starts in bulk so the shared scrollback budget
            // and its exact exhaustion boundary stay unchanged. A pattern
            // like ^foo|bar opens with Split instead and still scans on.
            if matches!(self.re.prog.first(), Some(Inst::Start)) {
                *budget = budget.saturating_sub(hay.len() - start);
                budget_exhausted = *budget == 0;
                break;
            }
        }
        RegexMatches {
            matches: out.into(),
            truncated,
            budget_exhausted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(pat: &str, hay: &str) -> Vec<(usize, usize)> {
        let re = Regex::compile(pat, false).expect("compiles");
        let chars: Vec<char> = hay.chars().collect();
        re.matcher().find_all(&chars, &mut 1_000_000, usize::MAX).matches
    }

    #[test]
    fn case_sensitive_patterns_keep_case() {
        let chars: Vec<char> = "Foo foo FOO".chars().collect();
        let find = |pat: &str| Regex::compile(pat, true).expect("compiles").matcher().find_all(&chars, &mut 1_000_000, usize::MAX).matches;
        assert_eq!(find("foo"), vec![(4, 7)]);
        assert_eq!(find("F[a-z]+"), vec![(0, 3)]);
        assert_eq!(find("\\w+"), vec![(0, 3), (4, 7), (8, 11)]);
        assert_eq!(all("\\w+", "Foo foo"), vec![(0, 3), (4, 7)]);
    }

    #[test]
    fn folding_keeps_one_character_per_cell() {
        for c in ('\0'..='\u{7f}').chain(['İ', 'ẞ', '猫']) {
            assert_eq!(fold(c), c.to_lowercase().next().unwrap());
        }
    }

    #[test]
    fn literals_fold_case() {
        assert_eq!(all("err", "ERROR err"), vec![(0, 3), (6, 9)]);
    }

    #[test]
    fn classes_dot_and_escapes() {
        assert_eq!(all(r"e\d+", "e12 e e9"), vec![(0, 3), (6, 8)]);
        assert_eq!(all("h.t", "hat hot h t"), vec![(0, 3), (4, 7), (8, 11)]);
        assert_eq!(all("[a-c]+", "abcd"), vec![(0, 3)]);
        assert_eq!(all("[^0-9]+", "ab12cd"), vec![(0, 2), (4, 6)]);
        assert_eq!(all(r"\.", "a.b"), vec![(1, 2)]);
    }

    #[test]
    fn shorthands_in_classes_match_the_same_sets_as_outside() {
        let hay: Vec<char> = "Abé _93!\tz".chars().collect();
        for case in [false, true] {
            let find = |pat: &str| Regex::compile(pat, case).expect("compiles").matcher().find_all(&hay, &mut 1_000_000, usize::MAX);
            for escape in [r"\d", r"\D", r"\w", r"\W", r"\s", r"\S"] {
                assert_eq!(find(&format!("[{escape}]+")), find(&format!("{escape}+")), "{escape}");
            }
        }
    }

    #[test]
    fn class_shorthands_combine_with_ranges_literals_and_negation() {
        assert_eq!(all(r"[\w.-]+", "foo-1.rs!"), vec![(0, 8)]);
        assert_eq!(all(r"[\dA-F]+", "1f G2"), vec![(0, 2), (4, 5)]);
        assert_eq!(all(r"[^\W_]+", "_Hi-42!"), vec![(1, 3), (4, 6)]);
        assert_eq!(all(r"[\S ]+", "a b\tc"), vec![(0, 3), (4, 5)]);
        assert_eq!(all(r"[\\d]+", r"1\d2"), vec![(1, 3)]);
    }

    #[test]
    fn repeats_are_greedy_and_optional() {
        assert_eq!(all("ab*c", "ac abc abbbc"), vec![(0, 2), (3, 6), (7, 12)]);
        assert_eq!(all("ab?c", "ac abc"), vec![(0, 2), (3, 6)]);
        assert_eq!(all("a+", "aaa b aa"), vec![(0, 3), (6, 8)]);
    }

    #[test]
    fn alternation_and_groups() {
        assert_eq!(all("cat|dog", "a dog, a cat"), vec![(2, 5), (9, 12)]);
        assert_eq!(all("(ab)+", "ababab x ab"), vec![(0, 6), (9, 11)]);
        assert_eq!(all("gr(a|e)y", "gray grey"), vec![(0, 4), (5, 9)]);
    }

    #[test]
    fn metachars_inside_classes_stay_literal() {
        assert_eq!(all("[|]", "a|b"), vec![(1, 2)]);
        assert_eq!(all("[(]|x", "(x"), vec![(0, 1), (1, 2)]);
        assert_eq!(all("a[)|]b", "a)b a|b"), vec![(0, 3), (4, 7)]);
    }

    #[test]
    fn a_repeat_opening_a_branch_keeps_its_split() {
        assert_eq!(all("a|b*", "bbb a"), vec![(0, 3), (4, 5)]);
        assert_eq!(all("x(a|b*)y", "xy xby xay"), vec![(0, 2), (3, 6), (7, 10)]);
        assert_eq!(all("a|b|c?d", "d cd b"), vec![(0, 1), (2, 4), (5, 6)]);
        assert_eq!(all("(c|d)*e", "e cde"), vec![(0, 1), (2, 5)]);
    }

    #[test]
    fn random_patterns_never_panic() {
        let alphabet: Vec<char> = "ab|()[]^-*+?.\\$d".chars().collect();
        let hay: Vec<char> = "ab|()[]-*.$d ba".chars().collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = 1 + (seed % 9) as usize;
            let pat: String = (0..len)
                .map(|i| alphabet[((seed >> (i * 5)) as usize) % alphabet.len()])
                .collect();
            if let Some(re) = Regex::compile(&pat, false) {
                re.matcher().find_all(&hay, &mut 10_000, 64);
            }
        }
    }

    #[test]
    fn anchors_bind_to_the_line() {
        assert_eq!(all("^err", "err noerr"), vec![(0, 3)]);
        assert_eq!(all("end$", "the end"), vec![(4, 7)]);
        assert_eq!(all("^all$", "all"), vec![(0, 3)]);
        assert!(all("^all$", "not all").is_empty());
    }

    #[test]
    fn matcher_reuse_resets_states_after_early_exits() {
        let re = Regex::compile("(ab|x)+", false).unwrap();
        let mut matcher = re.matcher();
        let text: Vec<_> = "abxx ab".chars().collect();
        assert!(matcher.find_all(&text, &mut 4, 10).budget_exhausted);
        assert!(matcher.find_all(&text, &mut 100, 0).truncated);
        assert!(matcher.find_all(&['b'], &mut 100, 10).matches.is_empty());
        assert_eq!(matcher.find_all(&text, &mut 100, 10).matches, [(0, 4), (5, 7)]);
    }

    #[test]
    fn anchored_search_charges_skipped_starts_after_hits_and_misses() {
        let re = Regex::compile("^x", false).unwrap();
        for (text, cost, hits) in [("xab", 7, vec![(0, 1)]), ("abc", 5, vec![])] {
            let hay: Vec<_> = text.chars().collect();
            for extra in 0..=1 {
                let mut budget = cost + extra;
                let found = re.matcher().find_all(&hay, &mut budget, 1);
                assert_eq!(found.matches, hits);
                assert_eq!(found.budget_exhausted, extra == 0);
                assert_eq!(budget, extra);
            }
        }
        assert_eq!(all("^foo|bar", "foo bar"), vec![(0, 3), (4, 7)]);
        assert_eq!(all("^foo|bar", "xbar"), vec![(1, 4)]);
    }

    #[test]
    fn malformed_patterns_refuse_to_compile() {
        for bad in ["", "(", "(ab", "a)", "[", "[]", "*a", "+", "a**", r"[\d-z]", r"[a-\w]"] {
            assert!(Regex::compile(bad, false).is_none(), "{bad:?} should not compile");
        }
    }

    #[test]
    fn budget_bails_instead_of_hanging() {
        let re = Regex::compile("(a+)+$", false).expect("compiles");
        let hay: Vec<char> = "a".repeat(5000).chars().chain("b".chars()).collect();
        let mut budget = 10_000usize;
        let found = re.matcher().find_all(&hay, &mut budget, usize::MAX);
        assert_eq!(budget, 0, "the budget stops the scan");
        assert!(found.budget_exhausted);
    }

    #[test]
    fn result_limit_keeps_the_newest_matches() {
        let re = Regex::compile("x", false).expect("compiles");
        let hay: Vec<char> = "xxxxx".chars().collect();
        let found = re.matcher().find_all(&hay, &mut 100, 3);
        assert_eq!(found.matches, vec![(2, 3), (3, 4), (4, 5)]);
        assert!(found.truncated);
        assert!(!found.budget_exhausted);
    }

    #[test]
    fn literal_skips_spend_the_work_budget() {
        let re = Regex::compile("z", false).expect("compiles");
        let hay: Vec<char> = "aaaaaaaa".chars().collect();
        let mut budget = 3;
        let found = re.matcher().find_all(&hay, &mut budget, usize::MAX);
        assert!(found.matches.is_empty());
        assert!(found.budget_exhausted);
        assert_eq!(budget, 0);
    }
}
