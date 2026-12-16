use super::normalize_alias;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Rank {
    Exact,
    Partial,
    Words,
}

fn separator(unit: char) -> bool {
    unit.is_whitespace()
        || matches!(
            unit,
            '-' | '_' | '.' | '·' | '•' | '‐'..='―' | '．' | '－' | '＿'
        )
}

pub(super) fn compact(name: &str) -> String {
    name.chars()
        .filter(|&unit| !separator(unit))
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn equal(left: &str, right: &str) -> bool {
    let left_compact = compact(left);
    normalize_alias(left) == normalize_alias(right)
        || (!left_compact.is_empty() && left_compact == compact(right))
}

fn words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for group in name.split(separator).filter(|part| !part.is_empty()) {
        let mut units = group.char_indices().peekable();
        let mut start = 0;
        let mut previous: Option<char> = None;
        while let Some((offset, unit)) = units.next() {
            if previous.is_some_and(|prior| {
                unit.is_ascii_uppercase()
                    && (prior.is_ascii_lowercase()
                        || (prior.is_ascii_uppercase()
                            && units
                                .peek()
                                .is_some_and(|(_, next)| next.is_ascii_lowercase())))
            }) {
                out.push(group[start..offset].to_lowercase());
                start = offset;
            }
            previous = Some(unit);
        }
        out.push(group[start..].to_lowercase());
    }
    out
}

fn weak_text(name: &str) -> bool {
    let mut parts = name.split(separator).filter(|part| !part.is_empty());
    let first = parts.next().unwrap_or_default();
    !matches!(
        first,
        "open"
            | "launch"
            | "exec"
            | "execute"
            | "run"
            | "sudo"
            | "delete"
            | "erase"
            | "format"
            | "transfer"
            | "password"
            | "registry"
            | "admin"
            | "pay"
    ) && ![
        "打开",
        "启动",
        "运行",
        "执行",
        "删除",
        "格式化",
        "转账",
        "付款",
        "密码",
        "提权",
        "注册表",
    ]
    .iter()
    .any(|prefix| name.starts_with(*prefix))
}

pub(super) struct Query {
    normalized: String,
    compact: String,
    terms: Vec<String>,
    weak: bool,
    explicit_initials: bool,
}

impl Query {
    pub(super) fn new(name: &str, with_document: bool) -> Self {
        let normalized = normalize_alias(name);
        let parts: Vec<_> = normalized.split('+').map(str::trim).collect();
        let explicit_initials = parts.len() >= 2
            && parts.last().is_some_and(|part| {
                part.len() >= 2 && part.bytes().all(|unit| unit.is_ascii_alphabetic())
            })
            && parts[..parts.len() - 1]
                .iter()
                .all(|part| part.len() == 1 && part.bytes().all(|unit| unit.is_ascii_alphabetic()));
        let compact = if explicit_initials {
            parts.concat()
        } else {
            compact(name)
        };
        let weak = !with_document
            && (explicit_initials
                || name
                    .chars()
                    .all(|unit| unit.is_alphanumeric() || separator(unit)))
            && weak_text(&normalized);
        Self {
            normalized,
            compact,
            terms: words(name),
            weak,
            explicit_initials,
        }
    }

    pub(super) fn rank(&self, label: &str) -> Option<Rank> {
        if label.len() > 2048 {
            return None;
        }
        if self.normalized == normalize_alias(label)
            || (!self.explicit_initials
                && !self.compact.is_empty()
                && self.compact == compact(label))
        {
            return Some(Rank::Exact);
        }
        if !self.weak
            || !label
                .chars()
                .all(|unit| unit.is_alphanumeric() || separator(unit))
        {
            return None;
        }
        let label_compact = compact(label);
        let length = self.compact.chars().count();
        let prefix_min = if self.compact.is_ascii() { 4 } else { 3 };
        if !self.explicit_initials
            && length >= prefix_min
            && (label_compact.starts_with(self.compact.as_str())
                || (length > prefix_min && label_compact.contains(self.compact.as_str())))
        {
            return Some(Rank::Partial);
        }
        let label_words = words(label);
        if !self.explicit_initials
            && self.terms.len() >= 2
            && self.terms.len() <= label_words.len()
            && self
                .terms
                .iter()
                .zip(&label_words)
                .all(|(term, word)| term.chars().count() >= 2 && word.starts_with(term.as_str()))
        {
            return Some(Rank::Words);
        }
        let (last, leading) = label_words.split_last()?;
        if leading.is_empty()
            || !label_words
                .iter()
                .all(|term| term.bytes().all(|unit| unit.is_ascii_alphabetic()))
        {
            return None;
        }
        let mut initials: String = leading
            .iter()
            .filter_map(|term| term.chars().next())
            .collect();
        if self
            .compact
            .strip_prefix(initials.as_str())
            .is_some_and(|tail| tail.len() >= 2 && tail == last.as_str())
        {
            return Some(Rank::Words);
        }
        initials.extend(last.chars().take(1));
        (!self.explicit_initials && initials.len() >= 3 && self.compact == initials)
            .then_some(Rank::Words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_names_and_separators_outrank_partial_names() {
        let query = Query::new("  Fable  Field  ", false);
        assert_eq!(query.rank("fable-field"), Some(Rank::Exact));
        assert_eq!(query.rank("FableField"), Some(Rank::Exact));
        assert_eq!(query.rank("Fable Field Extra"), Some(Rank::Partial));
        assert_eq!(query.rank("North Fable Field"), Some(Rank::Partial));
        assert_eq!(query.rank("Fable+Field"), None);
        assert_eq!(
            Query::new("星图工具", false).rank("星图 工具"),
            Some(Rank::Exact)
        );
    }

    #[test]
    fn words_and_initials_are_derived_from_labels() {
        for query in ["Amb Mos Desk", "AMDesk", "amdesk", "A + M + Desk", "AMD"] {
            assert_eq!(
                Query::new(query, false).rank("Amber Moss Desk"),
                Some(Rank::Words)
            );
        }
        assert_eq!(
            Query::new("PIVault", false).rank("PaperInkVault"),
            Some(Rank::Words)
        );
        assert_eq!(Query::new("AXDesk", false).rank("Amber Moss Desk"), None);
        assert_eq!(Query::new("AM", false).rank("Amber Moss Desk"), None);
        assert_eq!(Query::new("A++", false).rank("Amber Moss Desk"), None);
    }

    #[test]
    fn documents_and_sensitive_or_short_queries_do_not_guess() {
        for query in [
            "Amb",
            "AMDesk",
            "Amber Moss",
            "password",
            "Pay Amber",
            "打开星图",
            "星图",
        ] {
            for label in [
                "Amber Moss Desk",
                "Password Notebook",
                "Pay Amber Papers",
                "打开星图集",
                "星图库",
            ] {
                assert_eq!(Query::new(query, true).rank(label), None);
            }
        }
        assert_eq!(
            Query::new("password", false).rank("Password Notebook"),
            None
        );
        assert_eq!(Query::new("打开星图", false).rank("打开星图集"), None);
        assert_eq!(Query::new("星图", false).rank("星图库"), None);
        assert_eq!(
            Query::new("Amber-Moss Desk", true).rank("Amber Moss Desk"),
            Some(Rank::Exact)
        );
    }
}
