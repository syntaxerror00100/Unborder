//! Connects the window to the background process. The window is a separate process, so its
//! memory is only used while it is open, and a problem in it cannot interrupt input.
//!
//! Messages are lines of JSON over a loopback connection. The port and a secret token are
//! written to a file in the user's own profile.

use crate::{
    config::{Settings, Show},
    engine::Engine,
    geometry::Side,
    id::{self, DeviceId},
    layout::Cell,
    platform,
    screen::Monitor,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

/// Everything the window shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// This device. Always set, except in an empty view.
    pub id: Option<DeviceId>,
    pub name: String,
    pub cell: Cell,
    pub devices: Vec<DeviceView>,
    pub nearby: Vec<NearbyView>,
    pub pairing: Option<PairingView>,
    pub transfers: Vec<TransferView>,
    pub settings: Settings,
    /// Of this device, from left to right.
    pub monitors: Vec<Monitor>,
    /// The device the pointer is on, if it is not this one.
    pub focus: Option<DeviceId>,
    /// A problem to tell the user about.
    pub notice: Option<String>,
}

impl View {
    /// Whether the user has to compare a code.
    pub fn asks(&self) -> bool {
        self.pairing.as_ref().is_some_and(|p| p.code.is_some())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceView {
    pub id: DeviceId,
    pub name: String,
    pub cell: Cell,
    pub online: bool,
    /// Round trip in microseconds.
    pub latency: Option<u32>,
    /// The edge of this device that leads there, if any.
    pub edge: Option<Side>,
    /// Whether and where its screen is shown here.
    pub show: Option<Show>,
    /// It is connected and has a version that can show screens.
    pub has_video: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NearbyView {
    pub id: DeviceId,
    pub name: String,
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairingView {
    /// An answer has to come with this number. Otherwise it could be taken for the answer to a
    /// request that has replaced the one the user was looking at.
    pub id: u64,
    pub name: String,
    /// Absent while still connecting.
    pub code: Option<String>,
    /// The other device started this.
    pub incoming: bool,
    /// The user has to answer a question outside the window, too. See `guard`.
    pub asking: bool,
    /// Confirmed here, waiting for the other device.
    pub confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransferView {
    pub id: u64,
    pub device: DeviceId,
    pub label: String,
    pub incoming: bool,
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Command {
    Pair(DeviceId),
    PairAddress(String),
    ConfirmPairing(u64),
    CancelPairing(u64),
    Unpair(DeviceId),
    Move(DeviceId, Cell),
    /// Move it next to this device, on that side.
    Place(DeviceId, Side),
    /// Whether and where to show its screen.
    Show(DeviceId, Option<Show>),
    SendFiles(DeviceId, Vec<PathBuf>),
    StopTransfer(u64),
    Change(Settings),
    Rename(String),
    ShowReceived,
    DismissNotice,
    /// The user has closed the window.
    Closed,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ToWindow {
    View(Box<View>),
    /// Come to the front.
    Focus,
    /// Be seen, but leave the keyboard where it is. The user has not asked for this.
    Appear,
    /// Another window is already open.
    Close,
}

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    token: String,
}

fn endpoint_file(dir: &Path) -> PathBuf {
    dir.join("window.json")
}

pub fn serve(engine: Arc<Engine>, dir: &Path) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = id::encode_hex(&id::random::<32>());
    let endpoint = Endpoint {
        port: listener.local_addr()?.port(),
        token,
    };
    let text = serde_json::to_vec(&endpoint)?;
    platform::with_normal_rights(|| Ok(platform::write_private(&endpoint_file(dir), &text)?))?;

    thread::Builder::new()
        .name("window".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (engine, token) = (engine.clone(), endpoint.token.clone());
                thread::spawn(move || {
                    let _ = serve_window(engine, stream, &token);
                });
            }
        })?;
    Ok(())
}

fn serve_window(engine: Arc<Engine>, stream: TcpStream, token: &str) -> Result<()> {
    // Any program on this computer can connect, so check the token before anything else.
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut given = vec![0; token.len()];
    reader.read_exact(&mut given)?;
    ensure!(given == token.as_bytes(), "wrong token");
    // The limit belongs to this copy of the socket, so it has to be lifted here.
    reader.get_ref().set_read_timeout(None)?;

    let mut writer = stream.try_clone()?;
    let Some(window) = engine.window_opened() else {
        return write_line(&mut writer, &ToWindow::Close);
    };
    let updates = engine.clone();
    thread::spawn(move || {
        while let Some(message) = updates.next_update(window) {
            if write_line(&mut writer, &message).is_err() {
                break;
            }
            // Several changes in a row become one update.
            thread::sleep(Duration::from_millis(15));
        }
    });
    while let Ok(command) = read_line(&mut reader) {
        engine.command(command);
    }
    engine.window_closed(window);
    Ok(())
}

/// The window's end of the connection.
pub fn connect(dir: &Path) -> Result<(BufReader<TcpStream>, TcpStream)> {
    let endpoint: Endpoint = serde_json::from_slice(&fs::read(endpoint_file(dir))?)?;
    // By default, the system keeps trying for seconds if the background process is gone.
    let address = (Ipv4Addr::LOCALHOST, endpoint.port).into();
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(300))?;
    stream.set_nodelay(true)?;
    stream.write_all(endpoint.token.as_bytes())?;
    Ok((BufReader::new(stream.try_clone()?), stream))
}

pub fn write_line<T: Serialize>(stream: &mut TcpStream, message: &T) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(stream.write_all(&line)?)
}

pub fn read_line<T: DeserializeOwned>(reader: &mut BufReader<TcpStream>) -> Result<T> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    ensure!(!line.is_empty(), "closed");
    serde_json::from_str(&line).context("unexpected message")
}
