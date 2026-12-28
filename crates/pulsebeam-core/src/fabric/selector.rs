//! Opaque Fabric namespace, expression and publication matching.
use crate::identity::PublicationId;

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidSelector;

pub fn valid_namespace(namespace: &str) -> bool {
    (1..=128).contains(&namespace.len()) && !namespace.contains('\0')
}

pub fn valid_name(namespace: &str, key: &str, expression: bool) -> bool {
    valid_namespace(namespace)
        && (1..=1024).contains(&key.len())
        && !key.contains('\0')
        && key.split('/').all(|part| {
            !part.is_empty()
                && if expression {
                    part == "**" || !part.contains("**")
                } else {
                    !part.contains('*')
                }
        })
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Selector {
    namespace: String,
    expression: String,
    publication: Option<PublicationId>,
}

impl Selector {
    pub fn new(
        namespace: String,
        expression: String,
        publication: Option<PublicationId>,
    ) -> Result<Self, InvalidSelector> {
        if !valid_name(&namespace, &expression, publication.is_none())
            || publication.is_some_and(|id| PublicationId::try_from_bytes(*id.as_bytes()).is_err())
        {
            return Err(InvalidSelector);
        }
        Ok(Self {
            namespace,
            expression,
            publication,
        })
    }

    pub fn identifies(&self, id: PublicationId, namespace: &str, key: &str) -> bool {
        self.publication == Some(id) && self.namespace == namespace && self.expression == key
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn expression(&self) -> &str {
        &self.expression
    }

    pub fn publication(&self) -> Option<PublicationId> {
        self.publication
    }

    pub fn matches(&self, namespace: &str, key: &str, id: &[u8]) -> bool {
        self.namespace == namespace
            && self
                .publication
                .is_none_or(|p| p.as_bytes().as_slice() == id)
            && valid_name(namespace, key, false)
            && matches_segments(self.expression.split('/'), key.split('/'))
    }
}

/// For already validated expressions and concrete segments. Typed endpoint
/// names can use the same matcher without formatting or allocating a key.
pub fn matches_segments<'a>(
    expression: impl Iterator<Item = &'a str> + Clone,
    key: impl Iterator<Item = &'a str> + Clone,
) -> bool {
    glob(expression, key, "**", |pattern, segment| {
        pattern == "*"
            || pattern == segment
            || (pattern.contains('*') && glob(pattern.chars(), segment.chars(), '*', |a, b| a == b))
    })
}

// A wildcard absorbs one more item on mismatch. Only the most recent star
// needs a restart point, so adjacent whole-segment stars cannot branch.
fn glob<T: PartialEq + Copy>(
    mut pattern: impl Iterator<Item = T> + Clone,
    mut input: impl Iterator<Item = T> + Clone,
    star: T,
    matches: impl Fn(T, T) -> bool,
) -> bool {
    let mut restart = None;
    loop {
        let next = pattern.next();
        if next.as_ref() == Some(&star) {
            restart = Some((pattern.clone(), input.clone()));
            continue;
        }
        match (next, input.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if matches(a, b) => continue,
            _ => {}
        }
        let Some((suffix, remaining)) = &mut restart else {
            return false;
        };
        if remaining.next().is_none() {
            return false;
        }
        pattern = suffix.clone();
        input = remaining.clone();
    }
}
