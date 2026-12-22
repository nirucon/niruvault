//! The sync rules as one pure function (docs/DESIGN.md, "Sync").

use crate::hash::Hash;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    /// The folder is not here.
    Missing,
    /// Same content as the base.
    Same,
    /// Differs from the base (or there is no base and it exists).
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Server {
    pub head: Option<Hash>,
    pub trashed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Commit the local version on this head.
    Push(Option<Hash>),
    /// Swap in this version.
    Pull(Hash),
    /// No base and both sides exist: compare contents first.
    Import,
    /// Both changed: keep both, the owner chooses.
    Conflict,
    /// Both changed in a library: merge file by file.
    Merge,
    /// Deleted here, unchanged there: into the server's trash.
    Trash(Hash),
    /// Trashed there and unchanged here: remove the local copy.
    RemoveLocal,
    /// Gone on both sides: forget the base.
    Forget,
    /// Trashed there after changes we never had; the owner chooses.
    TrashedElsewhere,
}

pub fn decide(base: Option<Hash>, local: Local, server: Server, library: bool) -> Action {
    use Action::*;
    let Server { head, trashed } = server;
    match base {
        None => match (local, head) {
            (Local::Missing, None) => Nothing,
            (Local::Missing, Some(h)) => {
                if trashed {
                    Nothing
                } else {
                    Pull(h)
                }
            }
            (_, None) => Push(None),
            // Something here and a trashed project of the same name there:
            // what is here brings it back.
            (_, Some(h)) if trashed => Push(Some(h)),
            (_, Some(_)) => Import,
        },
        Some(b) => match local {
            Local::Missing => match head {
                None => Forget,
                Some(h) if trashed => {
                    let _ = h;
                    Forget
                }
                Some(h) if h == b => Trash(b),
                Some(h) => Pull(h),
            },
            Local::Same => match head {
                None => Push(None),
                Some(h) if h == b && trashed => RemoveLocal,
                Some(_) if trashed => TrashedElsewhere,
                Some(h) if h == b => Nothing,
                Some(h) => Pull(h),
            },
            Local::Changed => match head {
                None => Push(None),
                Some(h) if h == b => Push(Some(b)),
                Some(_) if library => Merge,
                Some(_) => Conflict,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u8) -> Hash {
        Hash([n; 32])
    }

    /// A tiny deterministic generator for the property tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<T: Copy>(&mut self, v: &[T]) -> T {
            v[(self.next() % v.len() as u64) as usize]
        }
    }

    #[test]
    fn the_table() {
        use Action::*;
        let s = |head, trashed| Server { head, trashed };
        assert_eq!(
            decide(None, Local::Changed, s(None, false), false),
            Push(None)
        );
        assert_eq!(
            decide(None, Local::Missing, s(Some(h(1)), false), false),
            Pull(h(1))
        );
        assert_eq!(
            decide(None, Local::Changed, s(Some(h(1)), false), false),
            Import
        );
        assert_eq!(
            decide(Some(h(1)), Local::Same, s(Some(h(1)), false), false),
            Nothing
        );
        assert_eq!(
            decide(Some(h(1)), Local::Changed, s(Some(h(1)), false), false),
            Push(Some(h(1)))
        );
        assert_eq!(
            decide(Some(h(1)), Local::Same, s(Some(h(2)), false), false),
            Pull(h(2))
        );
        assert_eq!(
            decide(Some(h(1)), Local::Changed, s(Some(h(2)), false), false),
            Conflict
        );
        assert_eq!(
            decide(Some(h(1)), Local::Changed, s(Some(h(2)), false), true),
            Merge
        );
        assert_eq!(
            decide(Some(h(1)), Local::Missing, s(Some(h(1)), false), false),
            Trash(h(1))
        );
        assert_eq!(
            decide(Some(h(1)), Local::Missing, s(Some(h(2)), false), false),
            Pull(h(2))
        );
        assert_eq!(
            decide(Some(h(1)), Local::Same, s(Some(h(1)), true), false),
            RemoveLocal
        );
        assert_eq!(
            decide(Some(h(1)), Local::Changed, s(Some(h(1)), true), false),
            Push(Some(h(1)))
        );
    }

    /// Properties over every input: local work is never thrown away.
    #[test]
    fn local_changes_are_never_discarded() {
        let mut r = Rng(0x9e3779b97f4a7c15);
        let heads = [None, Some(h(1)), Some(h(2)), Some(h(3))];
        for _ in 0..20_000 {
            let base = r.pick(&heads);
            let local = r.pick(&[Local::Missing, Local::Same, Local::Changed]);
            let server = Server {
                head: r.pick(&heads),
                trashed: r.pick(&[false, true]) && true,
            };
            let server = Server {
                trashed: server.trashed && server.head.is_some(),
                ..server
            };
            let library = r.pick(&[false, true]);
            let a = decide(base, local, server, library);
            let local_has_work =
                local == Local::Changed || (base.is_none() && local != Local::Missing);
            if local_has_work {
                // Something here that the server may not have: never pulled
                // over, never removed.
                assert!(
                    matches!(
                        a,
                        Action::Push(_) | Action::Import | Action::Conflict | Action::Merge
                    ),
                    "{base:?} {local:?} {server:?} -> {a:?}"
                );
            }
            match a {
                // A push always builds on the head the server has.
                Action::Push(e) => assert_eq!(e, server.head, "{base:?} {local:?} {server:?}"),
                // A local copy is removed only when it is the trashed head.
                Action::RemoveLocal => {
                    assert!(local == Local::Same && base == server.head && server.trashed)
                }
                // Trash only what is the head and unchanged elsewhere.
                Action::Trash(b) => {
                    assert!(Some(b) == server.head && !server.trashed && local == Local::Missing)
                }
                Action::Pull(v) => {
                    assert_eq!(Some(v), server.head);
                    assert!(local != Local::Changed);
                }
                _ => {}
            }
        }
    }
}
