/// Its doctest links the library as the toolchain's rustc built it
/// (tests/house-members.nix's house-members-shared-deps).
///
/// ```
/// assert_eq!(members_shared::answer(), 42);
/// ```
pub fn answer() -> u32 {
    42
}

// Its tests in a file of their own, which members-hello's package leaves
// out (tests/house-members.nix).
#[cfg(test)]
mod tests;
