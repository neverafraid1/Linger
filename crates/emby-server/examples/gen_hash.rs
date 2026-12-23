fn main() -> Result<(), String> {
    use argon2::{
        Argon2,
        password_hash::{PasswordHasher, SaltString},
    };
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
        .map_err(|error| error.to_string())?;
    let hash = Argon2::default()
        .hash_password(b"admin123", &salt)
        .map_err(|error| error.to_string())?
        .to_string();
    println!("{}", hash);
    Ok(())
}
