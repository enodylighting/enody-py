//! Controlled device peer for tests/test_native_io.py. A separate process so a
//! GIL regression cannot starve the simulated device. Never talks to hardware.
use enody::{message::*, wifi::*, Identifier};
use serde::{de::DeserializeOwned, Serialize};
use std::{collections::HashMap, io::Write, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn id() -> Identifier {
    Identifier::from_u128(1)
}
fn token() -> Token {
    Token {
        host_id: id(),
        key_id: "test".try_into().unwrap(),
        data: [7; 32].as_slice().try_into().unwrap(),
    }
}
async fn read<T: DeserializeOwned>(socket: &mut TcpStream) -> Result<T> {
    let len = socket.read_u16().await? as usize;
    if len > 4096 {
        return Err("oversized frame".into());
    }
    let mut data = vec![0; len];
    socket.read_exact(&mut data).await?;
    Ok(postcard::from_bytes(&data)?)
}
async fn write<T: Serialize>(socket: &mut TcpStream, value: &T) -> Result<()> {
    let data = postcard::to_allocvec(value)?;
    socket.write_u16(data.len() as u16).await?;
    socket.write_all(&data).await?;
    Ok(())
}
async fn event(
    socket: &mut TcpStream,
    noise: &mut snow::TransportState,
    message: Message,
    pairing: bool,
) -> Result<()> {
    let data = postcard::to_allocvec(&message)?;
    let mut encrypted = [0; WIFI_FRAME_PAYLOAD_MAX_LEN];
    let len = noise.write_message(&data, &mut encrypted)?;
    let payload = encrypted[..len].try_into().unwrap();
    let response = if pairing {
        Response::PairingNoise { payload }
    } else {
        Response::Noise { payload }
    };
    write(socket, &response).await
}
// What a subscribed client hears of, without a command: the fixture's state,
// or a transition it starts.
async fn push(
    socket: &mut TcpStream,
    noise: &mut snow::TransportState,
    fixture: FixtureEvent,
) -> Result<()> {
    let message = Message::Event(EventMessage {
        identifier: id(),
        context: None,
        resource: Some(id()),
        event: Event::Fixture(fixture),
    });
    event(socket, noise, message, false).await
}
// A gesture someone makes on the device, which names no resource.
async fn gesture(
    socket: &mut TcpStream,
    noise: &mut snow::TransportState,
    gesture: GestureEvent,
) -> Result<()> {
    let message = Message::Event(EventMessage {
        identifier: id(),
        context: None,
        resource: None,
        event: Event::Runtime(RuntimeEvent::Gesture(gesture)),
    });
    event(socket, noise, message, false).await
}
fn nearby_networks() -> [Network; 2] {
    let wifi = |ssid: &str, channel, auth| {
        Network::Wifi(WifiNetwork {
            ssid: Some(ssid.try_into().unwrap()),
            bssid: Some([2, 0, 0, 0, 0, channel]),
            channel: Some(channel),
            rssi: Some(-50),
            auth: Some(auth),
        })
    };
    [
        wifi("mesh", 6, WifiAuth::Open),
        wifi("studio", 11, WifiAuth::Secured),
    ]
}
// The firmware stores text settings as postcard strings.
fn text_setting(text: &str) -> SettingValue {
    postcard::to_allocvec(text)
        .unwrap()
        .as_slice()
        .try_into()
        .unwrap()
}
// Like the firmware: the fields a filter sets must all match.
fn matches(network: &Network, filter: &Network) -> bool {
    fn same<T: PartialEq>(filter: &Option<T>, value: &Option<T>) -> bool {
        filter.is_none() || filter == value
    }
    let (Network::Wifi(n), Network::Wifi(f)) = (network, filter);
    same(&f.ssid, &n.ssid)
        && same(&f.bssid, &n.bssid)
        && same(&f.channel, &n.channel)
        && same(&f.rssi, &n.rssi)
        && same(&f.auth, &n.auth)
}
async fn serve(mut socket: TcpStream, mode: String, number: usize) -> Result<()> {
    socket.set_nodelay(true)?;
    let first: Request = read(&mut socket).await?;
    if mode == "delayed" && number == 0 {
        // Withhold the handshake, then reply. The SDK has no new timeout in the
        // binding-only patch; the test process watchdog bounds a GIL regression.
        println!("waiting");
        std::io::stdout().flush()?;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let (pairing, mut noise, payload) = match first {
        Request::Hello { key_id, .. } => {
            let mut prologue = b"enody-v1 noise".to_vec();
            prologue.extend(key_id.as_bytes());
            prologue.extend(id().as_bytes());
            let noise = snow::Builder::new(WIFI_NOISE.parse()?)
                .psk(0, &[7; 32])?
                .prologue(&prologue)?
                .build_responder()?;
            let Request::Noise { payload } = read(&mut socket).await? else {
                return Err("expected Noise".into());
            };
            (false, noise, payload)
        }
        Request::PairingNoise { payload, .. } => {
            let noise = snow::Builder::new(WIFI_PAIRING_NOISE.parse()?)
                .prologue(b"enody-v1 pairing")?
                .build_responder()?;
            (true, noise, payload)
        }
        _ => return Err("expected hello".into()),
    };
    let mut buffer = [0; WIFI_FRAME_PAYLOAD_MAX_LEN];
    noise.read_message(&payload, &mut buffer)?;
    let len = noise.write_message(&[], &mut buffer)?;
    let payload = buffer[..len].try_into().unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    write(
        &mut socket,
        &if pairing {
            Response::PairingNoise { payload }
        } else {
            Response::Noise { payload }
        },
    )
    .await?;
    let mut noise = noise.into_transport_mode()?;
    if pairing {
        for e in [
            TokenEvent::GenerateApproval("Approve test peer".try_into().unwrap()),
            TokenEvent::Generated(token()),
        ] {
            tokio::time::sleep(Duration::from_millis(250)).await;
            event(
                &mut socket,
                &mut noise,
                Message::Event(EventMessage {
                    identifier: id(),
                    context: None,
                    resource: None,
                    event: Event::Runtime(RuntimeEvent::Token(e)),
                }),
                true,
            )
            .await?;
        }
        return Ok(());
    }
    let mut withheld = false;
    let mut filters: Vec<enody::subject::Filter> = Vec::new();
    let mut state = FixtureState::new(Configuration::Blackbody(2700.0), Flux::Relative(0.0));
    let mut emitter = Flux::Relative(0.0);
    let mut held = vec![token().key_id];
    let ssid_key = SettingKey::try_from("dev.enody.wifi-ssid").unwrap();
    let mut settings = HashMap::from([(ssid_key.clone(), text_setting("mesh"))]);
    loop {
        let mut followed = false;
        let mut ending = None;
        let Request::Noise { payload } = read(&mut socket).await? else {
            return Err("expected encrypted command".into());
        };
        let len = noise.read_message(&payload, &mut buffer)?;
        let Message::Command(command) = postcard::from_bytes(&buffer[..len])? else {
            continue;
        };
        if !withheld
            && ((mode == "host-timeout"
                && matches!(command.command, Command::Host(HostCommand::Info)))
                || (mode == "display-timeout"
                    && matches!(
                        command.command,
                        Command::Fixture(FixtureCommand::Display(..))
                    )))
        {
            withheld = true;
            continue;
        }
        let response = match command.command.clone() {
            Command::Host(HostCommand::Info) => Event::Host(HostEvent::Info(HostInfo {
                identifier: id(),
                version: Version::new(1, 2, 3),
            })),
            Command::Host(HostCommand::Fixture(HostFixtureCommand::Count)) => {
                Event::Host(HostEvent::Fixture(HostFixtureEvent::Count(1)))
            }
            Command::Host(HostCommand::Fixture(HostFixtureCommand::Info(_))) => {
                Event::Host(HostEvent::Fixture(HostFixtureEvent::Info(FixtureInfo {
                    identifier: id(),
                })))
            }
            Command::Fixture(FixtureCommand::Source(FixtureSourceCommand::Count)) => {
                Event::Fixture(FixtureEvent::Source(FixtureSourceEvent::Count(1)))
            }
            Command::Fixture(FixtureCommand::Source(FixtureSourceCommand::Info(_))) => {
                Event::Fixture(FixtureEvent::Source(FixtureSourceEvent::Info(SourceInfo {
                    identifier: id(),
                })))
            }
            Command::Source(SourceCommand::Emitter(SourceEmitterCommand::Count)) => {
                Event::Source(SourceEvent::Emitter(SourceEmitterEvent::Count(1)))
            }
            Command::Source(SourceCommand::Emitter(SourceEmitterCommand::Info(_))) => {
                let range = Flux::Relative(0.0)..=Flux::Relative(1.0);
                Event::Source(SourceEvent::Emitter(SourceEmitterEvent::Info(
                    EmitterInfo::new(id(), range),
                )))
            }
            Command::Fixture(FixtureCommand::Display(c, f)) => {
                // Like the firmware, push the change without waiting for the answer.
                state = FixtureState::new(c.clone(), f.clone());
                if !filters.is_empty() {
                    push(&mut socket, &mut noise, FixtureEvent::State(state.clone())).await?;
                }
                Event::Fixture(FixtureEvent::Display(c, f))
            }
            Command::Source(SourceCommand::Display(c, f)) => {
                Event::Source(SourceEvent::Display(c, f))
            }
            Command::Emitter(EmitterCommand::FluxSet(f)) => {
                emitter = f.clone();
                Event::Emitter(EmitterEvent::FluxSet(f))
            }
            Command::Fixture(FixtureCommand::State) => {
                Event::Fixture(FixtureEvent::State(state.clone()))
            }
            Command::Source(SourceCommand::State) => {
                let source = SourceState::new(state.configuration.clone(), state.flux.clone());
                Event::Source(SourceEvent::State(source))
            }
            Command::Emitter(EmitterCommand::State) => {
                let Flux::Relative(flux) = emitter.clone();
                Event::Emitter(EmitterEvent::State(EmitterState::new(flux)))
            }
            Command::Emitter(EmitterCommand::SpectralData(SpectralDataCommand::Info)) => {
                let info = SpectralDataInfo::new(id(), 380.0..=780.0, 0);
                Event::Emitter(EmitterEvent::SpectralData(SpectralDataEvent::Info(info)))
            }
            Command::Host(HostCommand::Network(NetworkCommand::Interface(command))) => {
                let interfaces = [NetworkInterface::Usb, NetworkInterface::Wifi];
                let answer = match command {
                    NetworkInterfaceCommand::Count => {
                        NetworkInterfaceEvent::Count(interfaces.len() as u32)
                    }
                    NetworkInterfaceCommand::Info(i) => {
                        let interface = interfaces[i as usize];
                        NetworkInterfaceEvent::Info(NetworkInterfaceInfo { interface })
                    }
                };
                Event::Host(HostEvent::Network(NetworkEvent::Interface(answer)))
            }
            Command::Host(HostCommand::Network(NetworkCommand::Scan(
                NetworkInterface::Wifi,
                filters,
            ))) => {
                let found: Vec<_> = nearby_networks()
                    .into_iter()
                    .filter(|n| filters.is_empty() || filters.iter().any(|f| matches(n, f)))
                    .collect();
                let found = Box::new(found.as_slice().try_into().unwrap());
                let end = Event::Host(HostEvent::Network(NetworkEvent::ScanComplete(found)));
                ending = Some((Duration::ZERO, end));
                Event::Host(HostEvent::Network(NetworkEvent::ScanStart(filters)))
            }
            Command::Host(HostCommand::Network(NetworkCommand::Join(
                NetworkInterface::Wifi,
                network,
                _,
            ))) => {
                let Network::Wifi(wifi) = &network;
                let end = match &wifi.ssid {
                    Some(ssid) => {
                        settings.insert(ssid_key.clone(), text_setting(ssid));
                        let joined = NetworkEvent::JoinComplete(network.clone());
                        Event::Host(HostEvent::Network(joined))
                    }
                    None => Event::Error(enody::Error::Unknown),
                };
                ending = Some((Duration::ZERO, end));
                Event::Host(HostEvent::Network(NetworkEvent::JoinStart(network)))
            }
            Command::Runtime(RuntimeCommand::Setting(command)) => {
                let answer = match command {
                    SettingCommand::Get(key) if key.as_str() == "dev.enody.wifi-password" => {
                        SettingEvent::Get(key, StoredSetting::Private)
                    }
                    SettingCommand::Get(key) => {
                        let stored = settings.get(&key).cloned();
                        SettingEvent::Get(
                            key,
                            stored.map_or(StoredSetting::Missing, StoredSetting::Public),
                        )
                    }
                    SettingCommand::Set(key, value) => {
                        settings.insert(key.clone(), value);
                        SettingEvent::Set(key)
                    }
                    SettingCommand::Delete(key) => {
                        settings.remove(&key);
                        SettingEvent::Delete(key)
                    }
                    SettingCommand::Reset => {
                        settings.clear();
                        SettingEvent::Reset
                    }
                };
                Event::Runtime(RuntimeEvent::Setting(answer))
            }
            Command::Runtime(RuntimeCommand::Token(TokenCommand::Generate)) => {
                Event::Runtime(RuntimeEvent::Token(TokenEvent::Generated(token())))
            }
            Command::Runtime(RuntimeCommand::Token(TokenCommand::Revoke(key))) => {
                match held.iter().position(|id| *id == key) {
                    Some(slot) => {
                        held.remove(slot);
                        Event::Runtime(RuntimeEvent::Token(TokenEvent::Revoked(key)))
                    }
                    // The firmware passes only Unsupported and TokenLimit through
                    // to the wire, so a key id it does not hold arrives as Unknown.
                    None => Event::Error(enody::Error::Unknown),
                }
            }
            Command::Runtime(RuntimeCommand::Token(TokenCommand::RevokeAll)) => {
                held.clear();
                Event::Runtime(RuntimeEvent::Token(TokenEvent::RevokedAll))
            }
            Command::Runtime(RuntimeCommand::Subscription(command)) => {
                let held = !filters.is_empty();
                let answer = match command {
                    SubscriptionCommand::Count => SubscriptionEvent::Count(filters.len() as u32),
                    SubscriptionCommand::Info(i) => {
                        SubscriptionEvent::Info(filters[i as usize].clone())
                    }
                    SubscriptionCommand::Add(filter) => {
                        if !filters.contains(&filter) {
                            filters.push(filter.clone());
                        }
                        SubscriptionEvent::Add(filter)
                    }
                    SubscriptionCommand::Remove(filter) => {
                        filters.retain(|f| *f != filter);
                        SubscriptionEvent::Remove(filter)
                    }
                    SubscriptionCommand::Clear => {
                        filters.clear();
                        SubscriptionEvent::Clear
                    }
                };
                // A new follower starts with the current state.
                followed = !held && !filters.is_empty();
                Event::Runtime(RuntimeEvent::Subscription(answer))
            }
            Command::Fixture(FixtureCommand::Transition(t)) if mode == "transitions" => {
                // Like the firmware: push the start to followers, answer with
                // it, and end the transition after the answer.
                let start = FixtureEvent::TransitionStart(state.clone(), t.clone());
                if !filters.is_empty() {
                    push(&mut socket, &mut noise, start.clone()).await?;
                }
                state = t.target.clone();
                let end = FixtureEvent::TransitionEnd(t.clone(), t.target);
                ending = Some((t.method.duration(), Event::Fixture(end)));
                Event::Fixture(start)
            }
            Command::Source(SourceCommand::Transition(t)) if mode == "transitions" => {
                let from = SourceState::new(state.configuration.clone(), state.flux.clone());
                let end = SourceEvent::TransitionEnd(t.clone(), t.target.clone());
                ending = Some((t.method.duration(), Event::Source(end)));
                Event::Source(SourceEvent::TransitionStart(from, t))
            }
            Command::Fixture(FixtureCommand::Transition(t)) => {
                println!("transition");
                std::io::stdout().flush()?;
                tokio::time::sleep(t.method.duration()).await;
                Event::Fixture(FixtureEvent::TransitionEnd(t.clone(), t.target))
            }
            Command::Source(SourceCommand::Transition(t)) => {
                println!("transition");
                std::io::stdout().flush()?;
                tokio::time::sleep(t.method.duration()).await;
                Event::Source(SourceEvent::TransitionEnd(t.clone(), t.target))
            }
            _ => Event::Error(enody::Error::Unsupported),
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        event(
            &mut socket,
            &mut noise,
            Message::Event(EventMessage::response_to(&command, response)),
            false,
        )
        .await?;
        if let Some((duration, end)) = ending {
            tokio::time::sleep(duration).await;
            let message = Message::Event(EventMessage::response_to(&command, end));
            event(&mut socket, &mut noise, message, false).await?;
        }
        if followed && mode == "gestures" {
            // Two taps, the second held, then a release.
            for made in [GestureEvent::Hold(2), GestureEvent::HoldEnd] {
                gesture(&mut socket, &mut noise, made).await?;
            }
        } else if followed && mode != "transitions" {
            push(&mut socket, &mut noise, FixtureEvent::State(state.clone())).await?;
        }
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(25)).await;
        std::process::exit(2);
    });
    let mode = std::env::args().nth(1).unwrap_or_default();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    println!("{}", listener.local_addr()?);
    std::io::stdout().flush()?;
    let mut number = 0;
    loop {
        let (socket, _) = listener.accept().await?;
        let mode = mode.clone();
        let n = number;
        number += 1;
        tokio::spawn(async move {
            let _ = serve(socket, mode, n).await;
        });
    }
}
