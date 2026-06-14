//! `db-server` — a PostgreSQL-wire network daemon wrapping `db-engine`.
//!
//! Speaks the PostgreSQL wire protocol (via [`pgwire`]) so any Postgres client —
//! `psql`, DBeaver, DataGrip, JDBC, `psycopg`, … — can connect to BarrelDB with
//! no custom driver. It is a thin translation layer: SQL text in → [`Database::execute`]
//! → result rows out.
//!
//! Usage:
//! ```text
//! db-server [PATH]   # opens PATH.db + PATH.wal (default: ./barreldb), listens on 127.0.0.1:5432
//! ```
//!
//! The engine is currently single-connection, so a single [`Database`] is shared
//! behind a `Mutex`: multiple clients may connect, but their statements are
//! serialized. There is **no authentication** (any user/password is accepted) —
//! it binds to localhost and is intended for local development and GUI access.

use std::fs::File;
use std::io::BufReader;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::sasl::scram::{ScramAuth, gen_salted_password};
use pgwire::api::auth::{AuthSource, DefaultServerParameterProvider, LoginInfo, Password};
use pgwire::api::auth::StartupHandler;
use pgwire::api::portal::{Format, Portal};
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{
    DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldInfo, QueryResponse,
    Response, Tag,
};
use pgwire::api::stmt::{NoopQueryParser, StoredStatement};
use pgwire::api::{ClientInfo, PgWireServerHandlers, Type};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::tokio::process_socket;

use db_engine::{Database, Outcome, SqlValue};

/// PBKDF2 iteration count for SCRAM-SHA-256 password hashing.
const SCRAM_ITERATIONS: usize = 4096;

/// The shared engine handler. One instance backs every connection; the `Mutex`
/// serializes statements against the single-connection engine.
struct BarrelBackend {
    db: Arc<Mutex<Database>>,
    parser: Arc<NoopQueryParser>,
}

/// Wrap an engine error message as a Postgres `ERROR` response (keeps the
/// connection alive instead of dropping it).
fn pg_error(msg: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".to_owned(),
        "XX000".to_owned(),
        msg,
    )))
}

/// Whether a statement only reads (safe to run during a `Describe` to learn its
/// result columns without side effects).
fn is_read_only(sql: &str) -> bool {
    let u = sql.trim_start().to_uppercase();
    ["SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "WITH", "TABLE"]
        .iter()
        .any(|kw| u.starts_with(kw))
}

/// Build a row-description for `columns`. Every value is sent as Postgres `TEXT`
/// (its `Display` form), which encodes identically in text and binary framing —
/// simple and robust for a first cut.
fn fields_for(columns: &[String], format: &Format) -> Vec<FieldInfo> {
    columns
        .iter()
        .enumerate()
        .map(|(i, name)| FieldInfo::new(name.clone(), None, None, Type::TEXT, format.format_for(i)))
        .collect()
}

/// Encode a `SELECT` result set into a pgwire `QueryResponse`.
fn encode_select(
    columns: Vec<String>,
    rows: Vec<Vec<SqlValue>>,
    format: &Format,
) -> PgWireResult<Response> {
    let schema = Arc::new(fields_for(&columns, format));
    let mut data = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut enc = DataRowEncoder::new(schema.clone());
        for v in row {
            match v {
                SqlValue::Null => enc.encode_field(&None::<&str>)?,
                other => enc.encode_field(&other.to_string())?,
            }
        }
        data.push(Ok(enc.take_row()));
    }
    Ok(Response::Query(QueryResponse::new(schema, stream::iter(data))))
}

/// Map one engine [`Outcome`] to a pgwire [`Response`] (result set or command tag).
fn outcome_to_response(outcome: Outcome, format: &Format) -> PgWireResult<Response> {
    Ok(match outcome {
        Outcome::Select { columns, rows } => encode_select(columns, rows, format)?,
        // Postgres INSERT tag is "INSERT <oid> <rows>".
        Outcome::Insert { count } => {
            Response::Execution(Tag::new("INSERT").with_oid(0).with_rows(count))
        }
        Outcome::Update { count } => Response::Execution(Tag::new("UPDATE").with_rows(count)),
        Outcome::Delete { count } => Response::Execution(Tag::new("DELETE").with_rows(count)),
        Outcome::CreateTable { .. } => Response::Execution(Tag::new("CREATE TABLE")),
        Outcome::Begin => Response::Execution(Tag::new("BEGIN")),
        Outcome::Commit => Response::Execution(Tag::new("COMMIT")),
        Outcome::Rollback => Response::Execution(Tag::new("ROLLBACK")),
    })
}

impl BarrelBackend {
    /// Run a (possibly multi-statement) SQL batch and map each result.
    fn run(&self, sql: &str, format: &Format) -> PgWireResult<Vec<Response>> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(vec![Response::EmptyQuery]);
        }
        // Swallow session-setup statements we don't model (e.g. JDBC's `SET`).
        let upper = trimmed.to_uppercase();
        if upper.starts_with("SET ") || upper.starts_with("RESET ") {
            return Ok(vec![Response::Execution(Tag::new("SET"))]);
        }

        tracing::info!(target: "barreldb::query", sql = %trimmed, "execute");
        let outcomes = {
            let mut db = self.db.lock().expect("db mutex poisoned");
            db.execute(trimmed)
        }
        .map_err(|e| pg_error(e.to_string()))?;

        outcomes
            .into_iter()
            .map(|o| outcome_to_response(o, format))
            .collect()
    }

    /// Determine a statement's result columns without mutating data (read-only
    /// statements are executed; everything else describes as "no columns").
    fn describe_fields(&self, sql: &str, format: &Format) -> PgWireResult<Vec<FieldInfo>> {
        if !is_read_only(sql) {
            return Ok(Vec::new());
        }
        let outcomes = {
            let mut db = self.db.lock().expect("db mutex poisoned");
            db.execute(sql.trim())
        }
        .map_err(|e| pg_error(e.to_string()))?;
        for o in outcomes {
            if let Outcome::Select { columns, .. } = o {
                return Ok(fields_for(&columns, format));
            }
        }
        Ok(Vec::new())
    }
}

#[async_trait]
impl SimpleQueryHandler for BarrelBackend {
    async fn do_query<C>(&self, _client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        // Simple protocol always uses text framing.
        self.run(query, &Format::UnifiedText)
    }
}

#[async_trait]
impl ExtendedQueryHandler for BarrelBackend {
    type Statement = String;
    type QueryParser = NoopQueryParser;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        self.parser.clone()
    }

    async fn do_query<C>(
        &self,
        _client: &mut C,
        portal: &Portal<Self::Statement>,
        _max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let mut responses = self.run(&portal.statement.statement, &portal.result_column_format)?;
        Ok(if responses.is_empty() {
            Response::EmptyQuery
        } else {
            responses.remove(0)
        })
    }

    async fn do_describe_statement<C>(
        &self,
        _client: &mut C,
        stmt: &StoredStatement<Self::Statement>,
    ) -> PgWireResult<DescribeStatementResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let param_types = stmt
            .parameter_types
            .iter()
            .map(|t| t.clone().unwrap_or(Type::UNKNOWN))
            .collect();
        let fields = self.describe_fields(&stmt.statement, &Format::UnifiedText)?;
        Ok(DescribeStatementResponse::new(param_types, fields))
    }

    async fn do_describe_portal<C>(
        &self,
        _client: &mut C,
        portal: &Portal<Self::Statement>,
    ) -> PgWireResult<DescribePortalResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let fields =
            self.describe_fields(&portal.statement.statement, &portal.result_column_format)?;
        Ok(DescribePortalResponse::new(fields))
    }
}

/// A single-user credential store for SCRAM-SHA-256 authentication.
#[derive(Debug)]
struct ScramAuthDB {
    user: String,
    password: String,
}

#[async_trait]
impl AuthSource for ScramAuthDB {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        if login.user() != Some(self.user.as_str()) {
            return Err(pg_error("password authentication failed".to_owned()));
        }
        // SCRAM sends salt+iterations to the client, so a fresh salt per
        // handshake is fine: the server verifies the proof against the same
        // salted password it derives here.
        let salt = Vec::from(rand::random::<[u8; 16]>());
        let hashed = gen_salted_password(&self.password, &salt, SCRAM_ITERATIONS);
        Ok(Password::new(Some(salt), hashed))
    }
}

/// Hands the shared backend to every connection. With `auth` set, the startup
/// phase requires SCRAM-SHA-256; otherwise it is a no-op (no password).
struct Factory {
    handler: Arc<BarrelBackend>,
    auth: Option<Arc<ScramAuthDB>>,
    /// Server certificate bytes, used for SCRAM channel binding when TLS is on.
    cert: Option<Vec<u8>>,
}

impl PgWireServerHandlers for Factory {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.handler.clone()
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.handler.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        let params = Arc::new(DefaultServerParameterProvider::default());
        let handler = match &self.auth {
            Some(auth) => {
                let mut scram = ScramAuth::new(auth.clone());
                scram.set_iterations(SCRAM_ITERATIONS);
                if let Some(cert) = &self.cert {
                    let _ = scram.configure_certificate(cert);
                }
                StartupAuth::Scram(SASLAuthStartupHandler::new(params).with_scram(scram))
            }
            None => StartupAuth::Open(pgwire::api::NoopHandler),
        };
        Arc::new(handler)
    }
}

/// One concrete `StartupHandler` type that is either SCRAM or no-op, so the
/// factory can return a single type from `startup_handler`.
enum StartupAuth {
    Scram(SASLAuthStartupHandler<DefaultServerParameterProvider>),
    Open(pgwire::api::NoopHandler),
}

#[async_trait]
impl StartupHandler for StartupAuth {
    async fn on_startup<C>(
        &self,
        client: &mut C,
        message: pgwire::messages::PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        C: ClientInfo
            + futures::Sink<pgwire::messages::PgWireBackendMessage>
            + Unpin
            + Send
            + Sync,
        C::Error: std::fmt::Debug,
        PgWireError: From<<C as futures::Sink<pgwire::messages::PgWireBackendMessage>>::Error>,
    {
        match self {
            StartupAuth::Scram(h) => h.on_startup(client, message).await,
            StartupAuth::Open(h) => h.on_startup(client, message).await,
        }
    }
}

/// Build a TLS acceptor from a PEM certificate chain and private key.
fn build_tls(cert_path: &str, key_path: &str) -> anyhow::Result<(TlsAcceptor, Vec<u8>)> {
    let cert_bytes = std::fs::read(cert_path)?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(cert_path)?))
        .collect::<Result<Vec<CertificateDer>, _>>()?;
    let key: PrivateKeyDer = rustls_pemfile::private_key(&mut BufReader::new(File::open(key_path)?))?
        .ok_or_else(|| anyhow::anyhow!("no private key found in {key_path}"))?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok((TlsAcceptor::from(Arc::new(config)), cert_bytes))
}

/// Accept connections on `listener` forever, serving each against the shared
/// backend (optionally over TLS).
async fn serve(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    factory: Arc<Factory>,
) -> anyhow::Result<()> {
    loop {
        let (socket, peer) = listener.accept().await?;
        let factory = factory.clone();
        let tls = tls.clone();
        tracing::info!(%peer, "client connected");
        tokio::spawn(async move {
            if let Err(e) = process_socket(socket, tls, factory).await {
                tracing::error!(error = %e, "connection error");
            }
        });
    }
}

/// Build the shared backend factory for a database, with optional auth/TLS cert.
fn make_factory(db: Database, auth: Option<Arc<ScramAuthDB>>, cert: Option<Vec<u8>>) -> Arc<Factory> {
    Arc::new(Factory {
        handler: Arc::new(BarrelBackend {
            db: Arc::new(Mutex::new(db)),
            parser: Arc::new(NoopQueryParser::new()),
        }),
        auth,
        cert,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    // Config: positional path arg, otherwise environment variables.
    let base = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("BARRELDB_DATA").ok())
        .unwrap_or_else(|| "barreldb".to_string());
    let listen = std::env::var("BARRELDB_LISTEN").unwrap_or_else(|_| "127.0.0.1:5432".to_string());
    let user = std::env::var("BARRELDB_USER").ok();
    let password = std::env::var("BARRELDB_PASSWORD").ok();
    let tls_cert = std::env::var("BARRELDB_TLS_CERT").ok();
    let tls_key = std::env::var("BARRELDB_TLS_KEY").ok();

    let addr: SocketAddr = listen
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid BARRELDB_LISTEN '{listen}' (want host:port)"))?;

    // Authentication.
    let auth = match (user, password) {
        (Some(user), Some(password)) => Some(Arc::new(ScramAuthDB { user, password })),
        (None, None) => None,
        _ => anyhow::bail!("set both BARRELDB_USER and BARRELDB_PASSWORD, or neither"),
    };

    // Safety guard: refuse to expose an unauthenticated server off-loopback.
    if !addr.ip().is_loopback() && auth.is_none() {
        anyhow::bail!(
            "refusing to listen on non-loopback address {addr} without authentication — \
             set BARRELDB_USER and BARRELDB_PASSWORD (and ideally BARRELDB_TLS_CERT/KEY)"
        );
    }

    // TLS.
    let (tls, cert) = match (tls_cert, tls_key) {
        (Some(c), Some(k)) => {
            let (acceptor, cert_bytes) = build_tls(&c, &k)?;
            (Some(acceptor), Some(cert_bytes))
        }
        (None, None) => (None, None),
        _ => anyhow::bail!("set both BARRELDB_TLS_CERT and BARRELDB_TLS_KEY, or neither"),
    };
    if !addr.ip().is_loopback() && tls.is_none() {
        tracing::warn!(
            "listening off-loopback WITHOUT TLS — traffic is unencrypted; \
             set BARRELDB_TLS_CERT/KEY or terminate TLS at a proxy"
        );
    }

    let db = Database::open(format!("{base}.db"), format!("{base}.wal"))?;
    tracing::info!(database = %format!("{base}.db"), "opened BarrelDB");

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        %addr,
        auth = auth.is_some(),
        tls = tls.is_some(),
        "BarrelDB server listening"
    );

    serve(listener, tls, make_factory(db, auth, cert)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Open a throwaway BarrelDB and start the server on an ephemeral port,
    /// returning the port to connect to. `auth` optionally enables SCRAM.
    async fn start_server(auth: Option<Arc<ScramAuthDB>>) -> u16 {
        static N: AtomicU32 = AtomicU32::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let mut db_path = std::env::temp_dir();
        db_path.push(format!("barreldb-srv-{}-{}.db", std::process::id(), id));
        let mut wal_path = std::env::temp_dir();
        wal_path.push(format!("barreldb-srv-{}-{}.wal", std::process::id(), id));
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        let db = Database::open(&db_path, &wal_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let factory = make_factory(db, auth, None);
        tokio::spawn(async move {
            let _ = serve(listener, None, factory).await;
        });
        port
    }

    async fn connect(conn_str: &str) -> tokio_postgres::Client {
        let (client, conn) = tokio_postgres::connect(conn_str, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        client
    }

    #[tokio::test]
    async fn end_to_end_over_postgres_wire() {
        let port = start_server(None).await;
        let client = connect(&format!("host=127.0.0.1 port={port} user=postgres")).await;

        // DDL + DML via the simple/extended protocol.
        client
            .batch_execute("CREATE TABLE users (id INT, name TEXT, city_id INT)")
            .await
            .unwrap();
        client
            .batch_execute("CREATE TABLE cities (cid INT, cname TEXT)")
            .await
            .unwrap();
        let n = client
            .execute(
                "INSERT INTO users VALUES (1,'alice',10),(2,'bob',20),(3,'carol',10)",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(n, 3);
        client
            .batch_execute("INSERT INTO cities VALUES (10,'NYC'),(20,'LA')")
            .await
            .unwrap();

        // SELECT round-trips as TEXT fields.
        let rows = client
            .query("SELECT id, name FROM users WHERE id = 2", &[])
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let id: &str = rows[0].get(0);
        let name: &str = rows[0].get(1);
        assert_eq!((id, name), ("2", "bob"));

        // A join executed through the wire protocol.
        let rows = client
            .query(
                "SELECT u.name, c.cname FROM users u JOIN cities c ON u.city_id = c.cid ORDER BY u.id",
                &[],
            )
            .await
            .unwrap();
        let got: Vec<(String, String)> = rows
            .iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
            .collect();
        assert_eq!(
            got,
            vec![
                ("alice".into(), "NYC".into()),
                ("bob".into(), "LA".into()),
                ("carol".into(), "NYC".into()),
            ]
        );

        // Introspection: SHOW TABLES drives a GUI's schema discovery.
        let rows = client.query("SHOW TABLES", &[]).await.unwrap();
        let tables: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
        assert_eq!(tables, vec!["cities".to_string(), "users".to_string()]);

        // `SET` (sent by JDBC/DBeaver at startup) is accepted as a no-op.
        client.batch_execute("SET application_name = 'dbeaver'").await.unwrap();
    }

    #[tokio::test]
    async fn scram_auth_accepts_correct_password_and_rejects_wrong() {
        let auth = Arc::new(ScramAuthDB {
            user: "admin".to_string(),
            password: "s3cret".to_string(),
        });
        let port = start_server(Some(auth)).await;

        // Correct credentials connect and can query.
        let client = connect(&format!(
            "host=127.0.0.1 port={port} user=admin password=s3cret"
        ))
        .await;
        client.batch_execute("CREATE TABLE t (id INT)").await.unwrap();
        let rows = client.query("SHOW TABLES", &[]).await.unwrap();
        assert_eq!(rows.len(), 1);

        // Wrong password is rejected at startup.
        let bad = tokio_postgres::connect(
            &format!("host=127.0.0.1 port={port} user=admin password=wrong"),
            tokio_postgres::NoTls,
        )
        .await;
        assert!(bad.is_err(), "wrong password must be rejected");
    }
}
