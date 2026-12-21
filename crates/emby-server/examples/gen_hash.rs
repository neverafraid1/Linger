fn main() {
    use argon2::{
        Argon2,
        password_hash::{PasswordHasher, SaltString},
    };
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).unwrap();
    let hash = Argon2::default()
        .hash_password(b"admin123", &salt)
        .unwrap()
        .to_string();
    println!("{}", hash);
}
