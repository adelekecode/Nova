//! Random IDs of 16 bytes, which tell streams, servers, and terms apart.

use std::fmt;

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name([u8; 16]);

        impl $name {
            /// The ID that means "none". [`Self::random`] never returns it.
            pub const NONE: Self = Self([0; 16]);

            /// Creates an ID from its stored or sent form.
            #[must_use]
            pub const fn from_bytes(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }

            /// Returns its stored or sent form.
            #[must_use]
            pub const fn to_bytes(self) -> [u8; 16] {
                self.0
            }

            /// Returns whether this is [`Self::NONE`].
            #[must_use]
            pub fn is_none(self) -> bool {
                self == Self::NONE
            }

            /// Returns an ID that nobody can predict.
            ///
            /// # Errors
            ///
            /// Returns an error if the system has no random numbers.
            pub fn random() -> std::io::Result<Self> {
                loop {
                    let mut bytes = [0; 16];
                    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
                    if bytes != [0; 16] {
                        return Ok(Self(bytes));
                    }
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.iter().try_for_each(|byte| write!(formatter, "{byte:02x}"))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}({self})", stringify!($name))
            }
        }
    };
}

id!(
    /// Names the history of one database. Servers with different streams never exchange changes.
    StreamId
);
id!(
    /// Names one server. It is made once, and kept in the file `REPLICATION`.
    ServerId
);
id!(
    /// Tells apart two terms with the same number, which two promotions at the same time would give.
    TermId
);
