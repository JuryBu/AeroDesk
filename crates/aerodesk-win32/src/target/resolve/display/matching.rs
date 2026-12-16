use super::normalize_alias;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Rank {
    Exact,
    FirstAlias,
    SecondAlias,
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

fn han(unit: char) -> bool {
    matches!(unit, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{20000}'..='\u{323af}')
}

fn bilingual_aliases(normalized: &str) -> Option<[String; 2]> {
    let first_han = normalized.find(han)?;
    let first_latin = normalized.find(|unit: char| unit.is_ascii_alphabetic())?;
    let (prefix, second) = normalized.split_at(first_han.max(first_latin));
    let first = prefix.trim_end_matches([' ', '·', '•']);
    if first.len() == prefix.len()
        || prefix[first.len()..].matches(['·', '•']).count() > 1
        || first.contains(['·', '•'])
        || second.contains(['·', '•'])
    {
        return None;
    }
    for (part, chinese) in [
        (first, first_han < first_latin),
        (second, first_han > first_latin),
    ] {
        let letter = |unit: char| {
            if chinese {
                han(unit)
            } else {
                unit.is_ascii_alphabetic()
            }
        };
        if part.chars().filter(|unit| letter(*unit)).count() < 2
            || !part
                .chars()
                .all(|unit| letter(unit) || unit.is_ascii_digit() || separator(unit))
            || !weak_text(part)
        {
            return None;
        }
    }
    Some([first.to_owned(), second.to_owned()])
}

pub(super) struct Query {
    normalized: String,
    compact: String,
    terms: Vec<String>,
    weak: bool,
    explicit_initials: bool,
    pub(super) aliases: Option<[String; 2]>,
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
        let mixed_label = normalized.contains(han)
            && normalized.contains(|unit: char| unit.is_ascii_alphabetic())
            && normalized.contains(separator);
        let compact = if mixed_label {
            String::new()
        } else if explicit_initials {
            parts.concat()
        } else {
            compact(name)
        };
        let aliases = (!with_document)
            .then(|| bilingual_aliases(&normalized))
            .flatten();
        let weak = !with_document
            && !mixed_label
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
            aliases,
        }
    }

    pub(super) fn rank(&self, label: &str) -> Option<Rank> {
        if label.len() > 2048 {
            return None;
        }
        let normalized = normalize_alias(label);
        if let Some([first, second]) = &self.aliases {
            return if first == &normalized {
                Some(Rank::FirstAlias)
            } else if second == &normalized {
                Some(Rank::SecondAlias)
            } else if self.normalized == normalized
                || bilingual_aliases(&normalized) == self.aliases
            {
                Some(Rank::Exact)
            } else {
                None
            };
        }
        if self.normalized == normalized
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
    fn bilingual_segments_are_whole_labels_not_prefixes_or_titles() {
        for name in [
            "星舟阅读 Star Book",
            "星舟阅读·Star Book",
            "星舟阅读 • Star Book",
        ] {
            let query = Query::new(name, false);
            assert_eq!(query.rank("星舟阅读"), Some(Rank::FirstAlias));
            assert_eq!(query.rank("STAR  book"), Some(Rank::SecondAlias));
            assert_eq!(query.rank("Star-Book"), None);
            assert_eq!(query.rank("Star Book Pro"), None);
            assert_eq!(query.rank("星舟阅读 Star Book Pro"), None);
            assert_eq!(query.rank("星舟阅读 · Star Book"), Some(Rank::Exact));
            assert_eq!(Query::new(name, true).rank("星舟阅读"), None);
        }
        let reverse = Query::new("Star Book 星舟阅读", false);
        assert_eq!(reverse.rank("Star Book"), Some(Rank::FirstAlias));
        assert_eq!(reverse.rank("星舟阅读"), Some(Rank::SecondAlias));
        for name in [
            "星舟PC版",
            "星舟 · Star · Book",
            "星舟 Book 阅读",
            "Star Reader",
            "星舟 书店",
            "星舟 A",
        ] {
            assert!(Query::new(name, false).aliases.is_none());
        }
    }

    #[test]
    fn a_compacted_label_or_dashed_partial_does_not_prove_both_names() {
        let pair = Query::new("星舟阅读 StarBook", false);
        assert_eq!(pair.rank("星舟阅读StarBook"), None);
        assert_eq!(pair.rank("星舟阅读 · StarBook"), Some(Rank::Exact));
        for name in ["星舟阅读—Star", "星舟阅读-Star", "星舟阅读＿Star"] {
            let query = Query::new(name, false);
            assert_eq!(query.rank("星舟阅读StarBook"), None);
            assert_eq!(query.rank(name), Some(Rank::Exact));
        }
        for with_document in [false, true] {
            let name = "星舟阅读 3D Studio";
            let query = Query::new(name, with_document);
            assert_eq!(query.rank("星舟阅读3DStudio"), None);
            assert_eq!(query.rank(name), Some(Rank::Exact));
        }
        assert_eq!(
            Query::new("星舟阅读 StarBook", true).rank("星舟阅读StarBook"),
            None
        );
    }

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
