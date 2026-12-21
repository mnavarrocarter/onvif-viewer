//! Serializes listener reconfiguration away from the UI thread and owns its shutdown.
use crate::{
    config::{self, Config},
    server,
};
use std::sync::{Arc, RwLock, mpsc};
use tokio::sync::oneshot;
use viewer_core::{secrets::SecretStore, storage::Source};

type Reply = oneshot::Sender<Result<(), String>>;
/// The answer to a command, awaited on the main loop.
pub type Answer = oneshot::Receiver<Result<(), String>>;
enum Command {
    Apply(Config, Reply),
    /// The sender is dropped once the server has stopped.
    Shutdown(oneshot::Sender<()>),
}
#[derive(Clone)]
pub struct Controller {
    commands: mpsc::Sender<Command>,
    pub sources: Arc<RwLock<Vec<Source>>>,
}
impl Controller {
    /// Starts the controller, which starts the server if it is enabled. The
    /// answer reports whether it could; it is dropped without one if the
    /// controller's thread could not start.
    pub fn start(secrets: Box<dyn SecretStore>) -> (Self, Answer) {
        let (commands, rx) = mpsc::channel();
        let (startup, result) = oneshot::channel();
        let sources = Arc::new(RwLock::new(Vec::new()));
        let shared = sources.clone();
        let _ = std::thread::Builder::new()
            .name("lan-controller".into())
            .spawn(move || {
                let mut running = None;
                let initial = config::load(secrets.as_ref())
                    .map_err(|e| e.to_string())
                    .and_then(|config| apply(&mut running, config, &shared));
                let _ = startup.send(initial);
                while let Ok(command) = rx.recv() {
                    match command {
                        Command::Apply(config, reply) => {
                            let _ = reply.send(apply(&mut running, config, &shared));
                        }
                        Command::Shutdown(done) => {
                            drop(running.take());
                            drop(done);
                            break;
                        }
                    }
                }
            });
        (Self { commands, sources }, result)
    }
    pub fn apply(&self, config: Config) -> Answer {
        let (tx, rx) = oneshot::channel();
        if let Err(error) = self.commands.send(Command::Apply(config, tx))
            && let Command::Apply(_, reply) = error.0
        {
            let _ = reply.send(Err("LAN configuration worker stopped.".into()));
        }
        rx
    }
    /// Stops the server. The returned receiver is closed once it has stopped, after
    /// stopping every pan/tilt movement it started.
    pub fn shutdown(&self) -> oneshot::Receiver<()> {
        let (done, stopped) = oneshot::channel();
        let _ = self.commands.send(Command::Shutdown(done));
        stopped
    }
}
/// The server that is running, and the settings it was started with.
struct Running {
    config: Config,
    _server: server::Server,
}
fn start(
    config: Config,
    sources: &Arc<RwLock<Vec<Source>>>,
) -> Result<Running, server::StartError> {
    let server = server::start(config.clone(), sources.clone())?;
    Ok(Running {
        config,
        _server: server,
    })
}
/// Applies `config`, keeping the current server running if the new one cannot start.
fn apply(
    running: &mut Option<Running>,
    config: Config,
    sources: &Arc<RwLock<Vec<Source>>>,
) -> Result<(), String> {
    if !config.enabled {
        drop(running.take());
        return Ok(());
    }
    config::validate(&config).map_err(|e| e.to_string())?;
    // On a different address, start the new server before stopping the old one, so a
    // failure (such as a port in use) leaves the old one and its sessions untouched.
    if let Some(current) = running.as_ref()
        && (current.config.bind, current.config.port) != (config.bind, config.port)
    {
        match start(config.clone(), sources) {
            Ok(new) => {
                *running = Some(new);
                return Ok(());
            }
            // On the same port, the old server may hold an overlapping address itself,
            // such as 0.0.0.0 for 127.0.0.1: restart in place below.
            Err(error) if error.address_in_use && current.config.port == config.port => {}
            Err(error) => {
                return Err(format!(
                    "{error}. The LAN viewer is still running with its previous settings."
                ));
            }
        }
    }
    // The same address cannot be bound twice: stop the old server (joining it releases
    // the port) and, if the new one fails, start the old one again.
    let previous = running.take().map(|current| current.config);
    match start(config, sources) {
        Ok(new) => {
            *running = Some(new);
            Ok(())
        }
        Err(error) => {
            let Some(previous) = previous else {
                return Err(error.to_string());
            };
            match start(previous, sources) {
                Ok(old) => {
                    *running = Some(old);
                    Err(format!(
                        "{error}. The LAN viewer is still running with its previous settings."
                    ))
                }
                Err(_) => Err(format!("{error}. The LAN viewer is stopped.")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        time::Duration,
    };

    fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }
    fn config(port: u16, password: &str) -> Config {
        Config {
            enabled: true,
            bind: Ipv4Addr::LOCALHOST.into(),
            port,
            username: "user".into(),
            password: password.into(),
        }
    }
    /// The status line of an authenticated request, as user:password.
    fn status(port: u16) -> String {
        let Ok(mut socket) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
            return "refused".into();
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .write_all(
                format!(
                    "GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjpwYXNzd29yZA==\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response.lines().next().unwrap_or_default().to_owned()
    }

    #[test]
    fn a_failed_move_leaves_the_running_server_untouched() {
        let sources = Arc::new(RwLock::new(Vec::new()));
        let mut running = None;
        let port = free_port();
        apply(&mut running, config(port, "password"), &sources).unwrap();
        // A keep-alive connection would be closed if the server restarted.
        let mut kept = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        kept.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let get = format!(
            "GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjpwYXNzd29yZA==\r\n\r\n"
        );
        // Reads one response, so the next one can be read from the same connection.
        let read_response = |stream: &mut TcpStream| {
            let mut response = Vec::new();
            let mut byte = [0; 1];
            while !response.ends_with(b"\r\n\r\n") {
                assert_eq!(
                    stream.read(&mut byte).unwrap(),
                    1,
                    "the connection was closed"
                );
                response.push(byte[0]);
            }
            let head = String::from_utf8(response).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            head
        };
        kept.write_all(get.as_bytes()).unwrap();
        assert!(read_response(&mut kept).starts_with("HTTP/1.1 200"));
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        let error = apply(&mut running, config(taken_port, "password"), &sources).unwrap_err();
        assert!(error.contains("previous settings"), "{error}");
        kept.write_all(get.as_bytes()).unwrap();
        assert!(read_response(&mut kept).starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn a_move_to_an_overlapping_address_restarts_in_place() {
        let sources = Arc::new(RwLock::new(Vec::new()));
        let mut running = None;
        let port = free_port();
        let everywhere = Config {
            bind: Ipv4Addr::UNSPECIFIED.into(),
            ..config(port, "password")
        };
        apply(&mut running, everywhere, &sources).unwrap();
        apply(&mut running, config(port, "password"), &sources).unwrap();
        assert_eq!(status(port), "HTTP/1.1 200 OK");
    }

    #[test]
    fn a_failed_restart_keeps_the_viewer_running() {
        let sources = Arc::new(RwLock::new(Vec::new()));
        let mut running = None;
        let port = free_port();
        apply(&mut running, config(port, "password"), &sources).unwrap();
        assert_eq!(status(port), "HTTP/1.1 200 OK");
        // Another program holds the new port.
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        let error = apply(&mut running, config(taken_port, "password"), &sources).unwrap_err();
        assert!(error.contains("previous settings"), "{error}");
        assert_eq!(status(port), "HTTP/1.1 200 OK");
        // Restarting on the same address still works, with the new settings.
        apply(&mut running, config(port, "another password"), &sources).unwrap();
        assert_eq!(status(port), "HTTP/1.1 401 Unauthorized");
        // A move to a free port releases the old one.
        let new_port = free_port();
        apply(&mut running, config(new_port, "password"), &sources).unwrap();
        assert_eq!(status(new_port), "HTTP/1.1 200 OK");
        assert_eq!(status(port), "refused");
        apply(
            &mut running,
            Config {
                enabled: false,
                ..config(new_port, "password")
            },
            &sources,
        )
        .unwrap();
        assert_eq!(status(new_port), "refused");
    }
}
