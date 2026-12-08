//! Private creator identity (TAG-02 supporting type).
//!
//! Creators are cheaply cloneable and compared/hashed by string content.
//! Interning never changes equality semantics: two interned creators with the
//! same text are the same pointer, and they still compare equal anyway.

use std::sync::Arc;

/// A private creator identifier, cheaply shared through `Arc`.
///
/// Equality, ordering and hashing all use the creator string content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrivateCreator(Arc<str>);

impl PrivateCreator {
    /// Creates a creator from `name` without consulting the intern table.
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        PrivateCreator(name.into())
    }

    /// Returns the shared creator for `name`.
    ///
    /// A data set repeats its creator string in the creator slot, in every
    /// private-keyed element's tag and in its block lookups, so each element
    /// used to allocate its own copy. Interning makes those share one string
    /// (B14). The table only grows with distinct creator names, which are few.
    pub fn intern(name: impl AsRef<str>) -> Arc<PrivateCreator> {
        use std::collections::HashMap;
        use std::sync::{LazyLock, Mutex};

        static INTERNED: LazyLock<Mutex<HashMap<Arc<str>, Arc<PrivateCreator>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        let name = name.as_ref();
        let mut interned = INTERNED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // `Arc<str>: Borrow<str>`, so a hit needs no allocation
        if let Some(creator) = interned.get(name) {
            return Arc::clone(creator);
        }
        let name: Arc<str> = Arc::from(name);
        let creator = Arc::new(PrivateCreator(name.clone()));
        interned.insert(name, Arc::clone(&creator));
        creator
    }

    /// The creator text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PrivateCreator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interning_shares_one_string_per_name() {
        // B14: the reader binds each creator element to a shared instance.
        let a = PrivateCreator::intern("ACME 1.2");
        let b = PrivateCreator::intern(String::from("ACME 1.2"));
        assert_eq!(
            std::sync::Arc::as_ptr(&a),
            std::sync::Arc::as_ptr(&b),
            "the same name interns to one instance"
        );
        assert_eq!(a.as_str(), "ACME 1.2");
        let c = PrivateCreator::intern("ACME 1.3");
        assert_eq!(c.as_str(), "ACME 1.3");
        assert_eq!(
            PrivateCreator::new("ACME 1.2"),
            *a,
            "interning keeps equality"
        );
    }

    #[test]
    fn equality_and_order_by_content() {
        let a = PrivateCreator::new("ACME 1.2");
        let b = PrivateCreator::new(format!("ACME {}", "1.2"));
        assert_eq!(a, b, "different Arc instances, same content");
        let c = PrivateCreator::new("ACME 1.3");
        assert!(a < c);
        assert_eq!(a.as_str(), "ACME 1.2");
        assert_eq!(a.to_string(), "ACME 1.2");
    }
}
