/// A types layout informaton, all sizes in bytes
pub(crate) fn next_aligned_addr(address: usize, align: usize) -> usize {
    match address % align {
        0 => address,
        delta => address + (align - delta),
    }
}
