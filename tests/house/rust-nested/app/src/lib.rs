pub fn answer() -> u32 {
    house_nested_vendored::answer()
}

#[cfg(test)]
mod tests {
    #[test]
    fn it_is_the_vendored_answer() {
        assert_eq!(super::answer(), 42);
    }
}
