use super::*;

/// Keep the original URL for the pool only. Never pass it to a child process.
pub(super) struct PgConnectionParams<'a> {
    pub(super) database_url: &'a str,
    pub(super) host: Option<String>,
    pub(super) hostaddr: Option<String>,
    pub(super) port: Option<String>,
    pub(super) user: Option<String>,
    pub(super) password: Option<String>,
    pub(super) database: String,
    pub(super) sslmode: Option<String>,
}

impl<'a> PgConnectionParams<'a> {
    pub(super) fn parse(database_url: &'a str) -> AppResult<Self> {
        let parsed = reqwest::Url::parse(database_url).map_err(|error| {
            AppError::InternalError(format!("Invalid PostgreSQL database URL: {error}"))
        })?;
        if !matches!(parsed.scheme(), "postgres" | "postgresql") {
            return Err(AppError::InternalError(
                "Unsupported PostgreSQL database URL scheme".into(),
            ));
        }
        let decode = |value: &str| {
            urlencoding::decode(value)
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| value.to_owned())
        };
        let mut params = Self {
            database_url,
            host: None,
            hostaddr: None,
            port: parsed.port().map(|port| port.to_string()),
            user: (!parsed.username().is_empty()).then(|| decode(parsed.username())),
            password: parsed.password().map(decode),
            database: decode(parsed.path().trim_start_matches('/')),
            sslmode: None,
        };
        if let Some(host) = parsed.host_str().filter(|s| !s.is_empty()) {
            params.set_host(decode(host), false)?;
        }
        // SQLx applies host and hostaddr in query order, with an explicit
        // Unix socket taking precedence over either TCP setting.
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "host" | "hostaddr" => params.set_host(value.into_owned(), key == "hostaddr")?,
                "port" => params.port = Some(Self::parse_port(&value)?),
                "user" => params.user = Some(value.into_owned()),
                "password" => params.password = Some(value.into_owned()),
                "dbname" => params.database = value.into_owned(),
                "sslmode" | "ssl-mode" => params.sslmode = Some(value.into_owned()),
                _ => {}
            }
        }
        params.resolve_endpoint_defaults()?;
        if params.database.is_empty() {
            params.database = std::env::var("PGDATABASE")
                .ok()
                .filter(|name| !name.is_empty())
                .or_else(|| params.user.clone())
                .or_else(|| std::env::var("PGUSER").ok())
                .unwrap_or_default();
        }
        // --dbname also interprets connection strings. Only a plain database
        // name may enter argv, even when the URL contains a dbname override.
        let name = &params.database;
        if name.is_empty()
            || name.contains('=')
            || name.starts_with("postgres://")
            || name.starts_with("postgresql://")
            || params.environment().any(|(_, value)| value.contains('\0'))
        {
            return Err(AppError::InternalError(
                "Invalid PostgreSQL connection parameters or database name".into(),
            ));
        }
        Ok(params)
    }

    fn set_host(&mut self, value: String, is_address: bool) -> AppResult<()> {
        if value.is_empty() || value.contains(',') {
            return Err(AppError::InternalError(
                "Backup requires a single PostgreSQL host".into(),
            ));
        }
        if is_address && value.parse::<std::net::IpAddr>().is_err() {
            return Err(AppError::InternalError(
                "Invalid PostgreSQL hostaddr".into(),
            ));
        }
        if !value.starts_with('/') && self.host.as_deref().is_some_and(|h| h.starts_with('/')) {
            return Ok(());
        }
        self.hostaddr = is_address.then(|| value.clone());
        self.host = Some(value);
        Ok(())
    }

    fn parse_port(value: &str) -> AppResult<String> {
        value
            .parse::<u16>()
            .map(|port| port.to_string())
            .map_err(|_| AppError::InternalError("Invalid PostgreSQL port".into()))
    }

    fn resolve_endpoint_defaults(&mut self) -> AppResult<()> {
        if self.host.is_none() {
            if let Ok(addr) = std::env::var("PGHOSTADDR") {
                self.set_host(addr, true)?;
            } else if let Ok(host) = std::env::var("PGHOST") {
                self.set_host(host, false)?;
            }
        }
        if self.port.is_none()
            && let Ok(port) = std::env::var("PGPORT")
        {
            self.port = Some(Self::parse_port(&port)?);
        }
        Ok(())
    }

    pub(super) fn environment(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("PGHOST", self.host.as_deref()),
            ("PGHOSTADDR", self.hostaddr.as_deref()),
            ("PGPORT", self.port.as_deref()),
            ("PGUSER", self.user.as_deref()),
            ("PGPASSWORD", self.password.as_deref()),
            ("PGDATABASE", Some(self.database.as_str())),
            ("PGSSLMODE", self.sslmode.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
    }

    pub(super) fn command(&self, tool: &str) -> Command {
        let mut command = Command::new(tool);
        // Never let an inherited libpq address override SQLx's final host.
        // Both tools must target exactly the database and schema reset below,
        // including when restoring older dumps that contain other schemas.
        command
            .env_remove("PGHOSTADDR")
            .envs(self.environment())
            .arg("--dbname")
            .arg(&self.database)
            .arg("--schema=public");
        command
    }
}

pub(super) fn build_pg_dump_command(params: &PgConnectionParams<'_>, output: &Path) -> Command {
    let mut command = params.command("pg_dump");
    command
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(output);
    command
}

pub(super) fn build_pg_restore_command(params: &PgConnectionParams<'_>, input: &Path) -> Command {
    let mut command = params.command("pg_restore");
    command
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--exit-on-error")
        .arg("--single-transaction")
        .arg(input);
    command
}

pub(super) fn build_pg_restore_list_command(input: &Path) -> Command {
    let mut command = Command::new("pg_restore");
    command.arg("--list").arg(input).stdout(Stdio::null());
    command
}

/// Both the incoming dump and the rollback dump must pass preflight before
/// the first schema reset. Keep the files in private staging until consumed.
pub(super) struct VerifiedDump(PathBuf);

pub(super) async fn verify_database_dump(input: &Path) -> AppResult<VerifiedDump> {
    let mut command = build_pg_restore_list_command(input);
    let list = run_command(&mut command, "pg_restore --list");
    tokio::time::timeout(DUMP_LIST_TIMEOUT, list)
        .await
        .map_err(|_| AppError::ValidationError("PostgreSQL dump verification timed out".into()))?
        .map_err(|error| {
            AppError::ValidationError(format!("Backup database dump is invalid: {error}"))
        })?;
    Ok(VerifiedDump(input.to_owned()))
}

pub(super) async fn create_database_dump(
    params: &PgConnectionParams<'_>,
    output: &Path,
) -> AppResult<VerifiedDump> {
    run_command(&mut build_pg_dump_command(params, output), "pg_dump").await?;
    verify_database_dump(output).await
}

pub(super) async fn run_database_restore(
    params: &PgConnectionParams<'_>,
    input: &VerifiedDump,
) -> AppResult<()> {
    let mut command = build_pg_restore_command(params, &input.0);
    // A clean schema avoids foreign-key conflicts with newer tables when
    // restoring a backup from an older version.
    emby_db::pool::reset_public_schema(params.database_url)
        .await
        .map_err(|error| {
            AppError::InternalError(format!(
                "Cannot reset database schema before restore: {error}"
            ))
        })?;
    run_command(&mut command, "pg_restore").await?;

    // Verify migration checksums and schema compatibility inside the rollback window.
    let verify_pool = emby_db::pool::create_pool(params.database_url, 2)
        .await
        .map_err(|error| {
            AppError::InternalError(format!(
                "Cannot open restored database for schema verification: {error}"
            ))
        })?;
    let migrate_result = emby_db::pool::run_migrations(&verify_pool).await;
    verify_pool.close().await;
    migrate_result.map_err(|error| {
        AppError::ValidationError(format!(
            "Restored backup schema is incompatible with this server version: {error}"
        ))
    })
}
