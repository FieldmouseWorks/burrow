pub fn twice(n: u32) -> u32 {
    house_single_helper::add(n, n)
}

#[cfg(test)]
mod tests {
    #[test]
    fn twice_adds_it_to_itself() {
        assert_eq!(super::twice(21), 42);
    }
}
