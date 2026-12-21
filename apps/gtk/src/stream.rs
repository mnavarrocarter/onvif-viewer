//! Connecting to a camera and playing its stream, shared by the grid tiles
//! and the camera windows.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use gst::prelude::*;
use gstreamer as gst;
use tokio::sync::{oneshot, watch};

use viewer_core::reconnect::StartError;
use viewer_core::storage::Source;

// Keep the RTSP jitter buffer bounded without forcing sinks to run unsynchronized.
const RTSP_LATENCY_MS: u32 = 500;

/// The profile with the fewest pixels, or the first one when no profile
/// has a known size. Grid tiles play it to keep the grid light.
pub(crate) fn lowest_resolution_profile(profiles: &[onvif::Profile]) -> Option<&onvif::Profile> {
    profiles
        .iter()
        .filter_map(|profile| match (profile.width, profile.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some((u64::from(width) * u64::from(height), profile))
            }
            _ => None,
        })
        .min_by_key(|(area, _)| *area)
        .map(|(_, profile)| profile)
        .or_else(|| profiles.first())
}

/// The profile a camera window plays: the selected one while the camera
/// still offers it, else the first that describes its video, else the
/// first one.
pub(crate) fn window_profile<'a>(
    profiles: &'a [onvif::Profile],
    selected: Option<&str>,
) -> Option<&'a onvif::Profile> {
    selected
        .and_then(|token| profiles.iter().find(|profile| profile.token == token))
        .or_else(|| {
            profiles.iter().find(|profile| {
                profile.codec.is_some() || profile.width.is_some() || profile.height.is_some()
            })
        })
        .or_else(|| profiles.first())
}

/// Which of the camera's profiles to stream. The camera is asked for its
/// profiles again, so the choice is made from its current ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProfileChoice {
    /// The lowest resolution, for a grid tile.
    Lowest,
    /// The selected profile, for a camera window; see [`window_profile`].
    Selected(Option<String>),
}

impl ProfileChoice {
    pub(crate) fn pick<'a>(&self, profiles: &'a [onvif::Profile]) -> Option<&'a onvif::Profile> {
        match self {
            Self::Lowest => lowest_resolution_profile(profiles),
            Self::Selected(token) => window_profile(profiles, token.as_deref()),
        }
    }
}

/// The outcome of connecting to a camera.
pub(crate) enum Connection {
    /// The camera's stream URI for the chosen profile, and that profile's
    /// name.
    Stream {
        uri: String,
        profile: String,
    },
    Failed(String),
}

/// A connection to a camera, made on a worker thread. Dropping it before
/// its outcome is reported cancels the attempt, and the outcome is never
/// reported.
pub(crate) struct Connecting {
    cancel: watch::Sender<bool>,
    task: Option<glib::JoinHandle<()>>,
    /// The outcome is being reported, so the task must not be aborted.
    reported: Rc<Cell<bool>>,
}

impl Drop for Connecting {
    fn drop(&mut self) {
        let _ = self.cancel.send(true);
        if let Some(task) = self.task.take()
            && !self.reported.get()
        {
            task.abort();
        }
    }
}

/// Connects to `source`'s camera on a new thread and asks it for the stream
/// of the profile `choice` picks. `done` gets the outcome on the main loop.
/// Fails only if the thread cannot start.
pub(crate) fn connect(
    source: &Source,
    choice: ProfileChoice,
    thread_name: &str,
    done: impl FnOnce(Connection) + 'static,
) -> std::io::Result<Connecting> {
    let address = source.address.clone();
    let username = source.username.clone();
    let password = source.password.clone();
    let (cancel, mut cancelled) = watch::channel(false);
    let (response_tx, response) = oneshot::channel();
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => {
                    let _ = response_tx.send(Connection::Failed(
                        "Could not initialize the camera connection.".into(),
                    ));
                    return;
                }
            };
            runtime.block_on(async move {
                let camera = match tokio::select! {
                    biased;
                    _ = cancelled.changed() => return,
                    result = onvif::connect(&address, &username, &password) => result,
                } {
                    Ok(camera) => camera,
                    Err(error) => {
                        let _ = response_tx.send(Connection::Failed(error.to_string()));
                        return;
                    }
                };
                let Some(profile) = choice.pick(&camera.profiles) else {
                    let _ = response_tx.send(Connection::Failed(
                        "The camera has no media profiles.".into(),
                    ));
                    return;
                };
                let result = tokio::select! {
                    biased;
                    _ = cancelled.changed() => return,
                    result = camera.stream_uri(&profile.token) => result,
                };
                let _ = response_tx.send(match result {
                    Ok(uri) => Connection::Stream {
                        uri,
                        profile: profile.name.clone(),
                    },
                    Err(error) => Connection::Failed(error.to_string()),
                });
            });
        })?;
    let reported = Rc::new(Cell::new(false));
    let reporting = Rc::clone(&reported);
    let task = glib::spawn_future_local(async move {
        let connection = response
            .await
            .unwrap_or_else(|_| Connection::Failed("Camera connection ended unexpectedly.".into()));
        reporting.set(true);
        done(connection);
    });
    Ok(Connecting {
        cancel,
        task: Some(task),
        reported,
    })
}

/// How a new player starts.
pub(crate) struct PlayerOptions {
    pub(crate) volume: f64,
    pub(crate) muted: bool,
    /// Posts the RTSP jitter buffer's `drop-msg` element messages on the
    /// player's bus, to show dropped packets.
    pub(crate) report_drops: bool,
}

/// A started stream.
pub(crate) struct Player {
    pub(crate) element: gst::Element,
    /// The stream's URI without credentials, which are passed separately.
    pub(crate) uri: String,
}

/// Plays `uri` into `picture` with `source`'s credentials.
pub(crate) fn start_player(
    uri: &str,
    source: &Source,
    picture: &gtk::Picture,
    options: &PlayerOptions,
) -> Result<Player, StartError> {
    gst::init().map_err(|_| StartError::setup("Could not initialize GStreamer."))?;
    let uri = without_credentials(uri)
        .ok_or_else(|| StartError::temporary("The camera returned an invalid stream URI."))?;
    let sink = gst::ElementFactory::make("gtk4paintablesink")
        .build()
        .map_err(|_| StartError::setup("The GStreamer GTK4 video sink is not installed."))?;
    let paintable = sink.property::<gtk::gdk::Paintable>("paintable");
    let player = gst::ElementFactory::make("playbin")
        .property("video-sink", &sink)
        .property("uri", uri.as_str())
        .property("volume", options.volume)
        .property("mute", options.muted)
        .build()
        .map_err(|_| StartError::setup("The GStreamer playback plugin is not installed."))?;
    let username = source.username.clone();
    let password = source.password.clone();
    let report_drops = options.report_drops;
    player.connect("source-setup", false, move |values| {
        if let Ok(source) = values[1].get::<gst::Element>() {
            if source
                .factory()
                .is_some_and(|factory| factory.name() == "rtspsrc")
            {
                source.set_property("latency", RTSP_LATENCY_MS);
                source.set_property("drop-on-latency", true);
                if report_drops {
                    source.connect("new-manager", false, |values| {
                        if let Ok(manager) = values[1].get::<gst::Element>() {
                            manager.connect("new-jitterbuffer", false, |values| {
                                if let Ok(buffer) = values[1].get::<gst::Element>() {
                                    buffer.set_property("post-drop-messages", true);
                                }
                                None
                            });
                        }
                        None
                    });
                }
            }
            if source.find_property("user-id").is_some()
                && source.find_property("user-pw").is_some()
            {
                source.set_property("user-id", &username);
                source.set_property("user-pw", &password);
            }
        }
        None
    });
    picture.set_paintable(Some(&paintable));
    if player.set_state(gst::State::Playing).is_err() {
        stop_player(player);
        picture.set_paintable(gtk::gdk::Paintable::NONE);
        return Err(StartError::temporary(
            "Could not start the stream. Check the camera and GStreamer plugins.",
        ));
    }
    Ok(Player {
        element: player,
        uri,
    })
}

/// Stops `player` on another thread, as RTSP teardown can block the main
/// loop.
pub(crate) fn stop_player(player: gst::Element) {
    std::thread::spawn(move || {
        let _ = player.set_state(gst::State::Null);
    });
}

/// `uri` without a user name or password, or `None` if it is not a valid
/// URI.
fn without_credentials(uri: &str) -> Option<String> {
    let mut uri = url::Url::parse(uri).ok()?;
    if !uri.username().is_empty() || uri.password().is_some() {
        uri.set_password(None).ok()?;
        uri.set_username("").ok()?;
    }
    Some(uri.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(token: &str, width: Option<u32>, height: Option<u32>) -> onvif::Profile {
        onvif::Profile {
            token: token.into(),
            name: token.into(),
            width,
            height,
            codec: None,
            audio_codec: None,
        }
    }

    #[test]
    fn chooses_the_smallest_pixel_area() {
        let profiles = [
            profile("large", Some(1920), Some(1080)),
            profile("small", Some(640), Some(480)),
            profile("narrow", Some(320), Some(1080)),
        ];
        assert_eq!(lowest_resolution_profile(&profiles).unwrap().token, "small");
    }

    #[test]
    fn ignores_missing_and_zero_dimensions_when_known_sizes_exist() {
        let profiles = [
            profile("missing", None, Some(1)),
            profile("zero", Some(0), Some(1)),
            profile("valid", Some(1280), Some(720)),
        ];
        assert_eq!(lowest_resolution_profile(&profiles).unwrap().token, "valid");
    }

    #[test]
    fn falls_back_to_first_when_no_resolution_is_known() {
        let profiles = [
            profile("first", None, None),
            profile("zero", Some(0), Some(720)),
            profile("missing", Some(640), None),
        ];
        assert_eq!(lowest_resolution_profile(&profiles).unwrap().token, "first");
        assert!(lowest_resolution_profile(&[]).is_none());
    }

    #[test]
    fn a_window_plays_the_selected_profile_while_the_camera_offers_it() {
        let profiles = [
            profile("bare", None, None),
            profile("main", Some(1920), Some(1080)),
            profile("sub", Some(640), Some(360)),
        ];
        let token = |choice: ProfileChoice| choice.pick(&profiles).map(|p| p.token.clone());
        assert_eq!(
            token(ProfileChoice::Selected(Some("sub".into()))).as_deref(),
            Some("sub")
        );
        // A selection the camera no longer offers, or none, falls back to
        // the first profile that describes its video.
        assert_eq!(
            token(ProfileChoice::Selected(Some("gone".into()))).as_deref(),
            Some("main")
        );
        assert_eq!(
            token(ProfileChoice::Selected(None)).as_deref(),
            Some("main")
        );
        assert_eq!(token(ProfileChoice::Lowest).as_deref(), Some("sub"));
        // Without any description, the first profile.
        let bare = [profile("first", None, None), profile("second", None, None)];
        assert_eq!(window_profile(&bare, None).unwrap().token, "first");
        assert!(window_profile(&[], Some("main")).is_none());
    }

    #[test]
    fn stream_uris_lose_their_credentials() {
        assert_eq!(
            without_credentials("rtsp://admin:secret@192.0.2.1:554/stream?a=1").as_deref(),
            Some("rtsp://192.0.2.1:554/stream?a=1")
        );
        assert_eq!(
            without_credentials("rtsp://192.0.2.1/stream").as_deref(),
            Some("rtsp://192.0.2.1/stream")
        );
        assert_eq!(without_credentials("not a uri"), None);
    }

    #[test]
    fn a_failed_connection_is_reported() {
        // Nothing listens on this port, so the connection is refused at once.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let source = Source {
            id: 1,
            name: "Camera".into(),
            address,
            username: String::new(),
            password: String::new(),
            model: String::new(),
            serial: String::new(),
            profiles: Vec::new(),
            selected_profile: None,
            needs_credentials: false,
            invalid_address: false,
        };
        crate::testing::with_main_context(|context| {
            let result = Rc::new(Cell::new(None));
            let slot = Rc::clone(&result);
            let _connecting = connect(&source, ProfileChoice::Lowest, "test-camera", move |c| {
                slot.set(Some(matches!(c, Connection::Failed(_))));
            })
            .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while result.get().is_none() {
                assert!(std::time::Instant::now() < deadline, "no answer");
                context.iteration(true);
            }
            assert_eq!(result.get(), Some(true));

            // A cancelled attempt is never reported.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let silent_source = Source {
                address: format!("http://{}", silent.local_addr().unwrap()),
                ..source
            };
            let reported = Rc::new(Cell::new(false));
            let flag = Rc::clone(&reported);
            let connecting = connect(
                &silent_source,
                ProfileChoice::Lowest,
                "test-camera",
                move |_| flag.set(true),
            )
            .unwrap();
            let _connection = silent.accept().unwrap();
            drop(connecting);
            let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while std::time::Instant::now() < until {
                context.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!reported.get(), "a cancelled connection was reported");
        });
    }
}
