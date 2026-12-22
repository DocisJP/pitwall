/// The total of two counters, or `None` when it does not fit.
pub fn total(a: u32, b: u32) -> Option<u32> {
    a.checked_add(b)
}
