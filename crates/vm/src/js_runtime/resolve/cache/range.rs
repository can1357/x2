//! npm ranges are a union of comparator sets. A bare version is exact, not Cargo's `^`.

use semver::{Comparator, Version};

#[derive(Clone, Copy)]
enum Op { Eq, Lt, Le, Gt, Ge }
struct Bound(Op, Version);
pub(super) struct Range(Vec<Vec<Bound>>);

impl Range {
    pub(super) fn parse(input: &str) -> Option<Self> {
        let mut alternatives = Vec::new();
        for group in input.split("||") {
            let mut bounds = Vec::new();
            let mut words = group.split_ascii_whitespace().peekable();
            while let Some(word) = words.next() {
                if words.peek() == Some(&"-") {
                    words.next();
                    expand(">=", word, &mut bounds)?;
                    expand("<=", words.next()?, &mut bounds)?;
                } else {
                    let op = [">=", "<=", "~>", "=", "<", ">", "^", "~"].into_iter().find(|op| word.starts_with(op)).unwrap_or("");
                    let value = &word[op.len()..];
                    expand(op, if value.is_empty() { words.next()? } else { value }, &mut bounds)?;
                }
            }
            alternatives.push(bounds);
        }
        Some(Self(alternatives))
    }

    pub(super) fn matches(&self, version: &Version) -> bool {
        self.0.iter().any(|group| {
            let mut admits_pre = version.pre.is_empty();
            group.iter().all(|Bound(op, bound)| {
                admits_pre |= !bound.pre.is_empty() && (bound.major, bound.minor, bound.patch) == (version.major, version.minor, version.patch);
                let order = version.cmp_precedence(bound);
                match op { Op::Eq => order.is_eq(), Op::Lt => order.is_lt(), Op::Le => order.is_le(), Op::Gt => order.is_gt(), Op::Ge => order.is_ge() }
            }) && admits_pre
        })
    }
}

fn expand(op: &str, value: &str, bounds: &mut Vec<Bound>) -> Option<()> {
    let value = value.strip_prefix('v').unwrap_or(value);
    if matches!(value, "*" | "x" | "X") {
        if op == ">" || op == "<" { bounds.push(Bound(Op::Lt, Version::new(0, 0, 0))); }
        return Some(());
    }
    if !value.as_bytes().first()?.is_ascii_digit() { return None; }
    let c: Comparator = value.parse().ok()?; // Parse just the version components; ignore Cargo's implicit operator.
    let fields = if c.patch.is_some() { 3 } else if c.minor.is_some() { 2 } else { 1 };
    let mut floor = Version::new(c.major, c.minor.unwrap_or(0), c.patch.unwrap_or(0));
    floor.pre = c.pre;
    let ceiling = |n: u8| -> Option<Version> {
        match n {
            1 => Some(Version::new(floor.major.checked_add(1)?, 0, 0)),
            2 => Some(Version::new(floor.major, floor.minor.checked_add(1)?, 0)),
            _ => Some(Version::new(floor.major, floor.minor, floor.patch.checked_add(1)?)),
        }
    };
    match op {
        ">=" => bounds.push(Bound(Op::Ge, floor)),
        "<" => bounds.push(Bound(Op::Lt, floor)),
        ">" if fields == 3 => bounds.push(Bound(Op::Gt, floor)),
        "<=" if fields == 3 => bounds.push(Bound(Op::Le, floor)),
        ">" => bounds.push(Bound(Op::Ge, ceiling(fields)?)),
        "<=" => bounds.push(Bound(Op::Lt, ceiling(fields)?)),
        "=" | "" if fields == 3 => bounds.push(Bound(Op::Eq, floor)),
        "=" | "" | "^" | "~" | "~>" => {
            let width = match op {
                "~" | "~>" => fields.min(2),
                "^" if floor.major > 0 => 1,
                "^" if floor.minor > 0 => fields.min(2),
                _ => fields,
            };
            bounds.push(Bound(Op::Lt, ceiling(width)?));
            bounds.push(Bound(Op::Ge, floor));
        }
        _ => return None,
    }
    Some(())
}
