//! Gives memory back to the system that the allocator kept after Nova freed it.
//!
//! The allocator of glibc keeps freed memory for later, and gives back only what is at the end of a heap. When other
//! programs need memory, Nova should return what it no longer uses. `malloc_trim` of glibc does that for every heap.
//!
//! This is the only code in Nova that the rule against `unsafe` code allows: one declaration of a C function that
//! takes and returns a number, and which glibc allows to be called at any time from any thread. Elsewhere, and on
//! systems without glibc, nothing here uses it.

/// Whether memory can be given back here.
pub const AVAILABLE: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

/// Gives free memory of the allocator back to the system. Returns whether there was any. This can take a few
/// milliseconds with a large heap, so call it where waiting is fine.
#[must_use]
pub fn give_back() -> bool {
    glibc::give_back()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc {
    #[allow(unsafe_code)]
    unsafe extern "C" {
        /// Returns the free memory at the end of each heap, and whole free pages within them, apart from `pad` bytes.
        /// Returns 1 if it gave back any.
        safe fn malloc_trim(pad: usize) -> core::ffi::c_int;
    }

    pub fn give_back() -> bool {
        malloc_trim(0) == 1
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod glibc {
    pub const fn give_back() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn giving_back_is_harmless_where_it_isnt_available() {
        let memory: Vec<Vec<u8>> = (0..64).map(|_| vec![1; 64 * 1024]).collect();
        drop(memory);
        let given = super::give_back();
        assert!(super::AVAILABLE || !given);
    }
}
