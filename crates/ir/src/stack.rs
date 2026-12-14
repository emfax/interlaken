//! Room on the stack for recursive passes over plans.
//!
//! Plans nest as deep as their queries and the policies rewriting them
//! make them: a secured plan on a type with several memberships is a
//! chain of joins, and the passes over it recurse once per level. On a
//! thread with a small stack (a test thread's 2 MiB, say) an unoptimized
//! build ran out. [`deep`] moves the rest of a pass to a fresh stack when
//! the current one is short, so plan depth isn't bounded by the caller's
//! thread.

/// Stack left, as `stacker` measures it, below which a pass continues on a
/// fresh stack: more than one level of any pass uses.
const RED_ZONE: usize = 256 * 1024;

/// The size of each fresh stack.
const STACK: usize = 4 * 1024 * 1024;

/// Run `f`, one level of a recursive pass, on a fresh stack if fewer than
/// [`RED_ZONE`] bytes are left, and in place otherwise.
pub(crate) fn deep<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(RED_ZONE, STACK, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert a recursion far deeper than a 2 MiB thread's stack allows
    /// completes when each level goes through [`deep`].
    #[test]
    fn deep_recursion_completes() {
        fn down(n: u32) -> u32 {
            // A frame of a few KiB, as a pass's levels are.
            let frame = std::hint::black_box([n; 1024]);
            if n == 0 { 0 } else { deep(|| down(n - 1)) + frame[0] % 2 }
        }
        let depth = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| down(5_000))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(depth, 2_500);
    }
}
