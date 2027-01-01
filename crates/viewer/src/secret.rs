use std::io;

pub(crate) fn generate() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::generate;

    #[test]
    fn a_secret_is_32_bytes_in_lowercase_hex() {
        let secret = generate().unwrap();
        let bytes = hex::decode(&secret).unwrap();
        assert_eq!(bytes.len(), 32);
        assert_eq!(hex::encode(bytes), secret);
    }

    #[test]
    fn two_secrets_differ() {
        assert_ne!(generate().unwrap(), generate().unwrap());
    }
}
