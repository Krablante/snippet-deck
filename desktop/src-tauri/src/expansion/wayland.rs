//! Linux Wayland input backend for compositors with `zwp_virtual_keyboard_v1`.
//!
//! Wayland has no protocol for global key capture. Physical input is read from
//! `/dev/input` with evdev, decoded through the compositor's XKB keymap, and
//! replacement text is sent through a temporary virtual keyboard. Niri's IPC
//! stream supplies the active layout index and invalidates the trigger buffer
//! when focus changes; other wlroots compositors still track layout toggles
//! through XKB actions.

use evdev::{Device, EventSummary, KeyCode};
use rdev::{Button, Event, EventType, Key};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Sender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use wayland_client::{
    protocol::{wl_keyboard, wl_registry, wl_seat},
    Connection, Dispatch, QueueHandle, WEnum,
};
use wl_clipboard_rs::{
    copy::{MimeType as CopyMime, Options, Source},
    paste::{self, ClipboardType, Error as PasteError, MimeType as PasteMime, Seat},
};
use xkbcommon::xkb;

mod virtual_keyboard {
    #![allow(
        dead_code,
        non_upper_case_globals,
        non_snake_case,
        non_camel_case_types,
        unused_imports,
        unused_unsafe,
        unused_variables,
        clippy::all
    )]
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/virtual-keyboard-unstable-v1.xml");
}

use virtual_keyboard::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

pub(super) fn is_wayland() -> bool {
    env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland")
}

static CONFIGURED_KEYMAP: OnceLock<Vec<u8>> = OnceLock::new();

fn configured_keymap() -> Option<&'static [u8]> {
    CONFIGURED_KEYMAP.get().map(Vec::as_slice)
}

enum Captured {
    Key { code: u16, value: i32 },
    Layout(u32),
    Focus,
    Rescan,
}

pub(super) fn listen(mut callback: impl FnMut(Event) + 'static) -> Result<(), String> {
    let keymap = fetch_keymap()?;
    let layout = niri_initial_layout();
    let mut decoder = KeyDecoder::new(keymap, layout);
    let (sender, receiver) = mpsc::channel();
    let active = Arc::new(Mutex::new(HashSet::new()));
    scan_devices(&sender, &active, true)?;
    spawn_hotplug(sender.clone(), Arc::clone(&active));
    if let Some(socket) = env::var_os("NIRI_SOCKET").map(PathBuf::from) {
        spawn_niri_events(socket, sender.clone());
    }
    while let Ok(message) = receiver.recv() {
        match message {
            Captured::Key { code, value } => {
                if (0x110..=0x117).contains(&code) {
                    if value == 1 {
                        callback(button_event());
                    }
                } else if let Some(event) = decoder.key_event(code, value) {
                    callback(event);
                }
            }
            Captured::Layout(index) => decoder.set_layout(index),
            Captured::Focus => callback(button_event()),
            Captured::Rescan => {}
        }
    }
    Ok(())
}

fn button_event() -> Event {
    Event {
        time: SystemTime::now(),
        event_type: EventType::ButtonPress(Button::Unknown(0)),
        name: None,
    }
}

type DeviceKey = (PathBuf, u64);

fn device_key(path: &Path) -> Option<DeviceKey> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (path.to_path_buf(), metadata.ino()))
}

fn scan_devices(
    sender: &Sender<Captured>,
    active: &Arc<Mutex<HashSet<DeviceKey>>>,
    initial: bool,
) -> Result<(), String> {
    let entries = match fs::read_dir("/dev/input") {
        Ok(entries) => entries,
        Err(_) if !initial => return Ok(()),
        Err(error) => return Err(format!("cannot read /dev/input: {error}")),
    };
    let mut keyboards = 0;
    let mut denied = 0;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let path = entry.path();
        let Some(key) = device_key(&path) else {
            continue;
        };
        if active.lock().unwrap().contains(&key) {
            continue;
        }
        let device = match Device::open(&path) {
            Ok(device) => device,
            Err(error) => {
                if error.kind() == ErrorKind::PermissionDenied {
                    denied += 1;
                }
                continue;
            }
        };
        let Some(keys) = device.supported_keys() else {
            continue;
        };
        let keyboard = keys.contains(KeyCode::KEY_A)
            && keys.contains(KeyCode::KEY_SPACE)
            && keys.contains(KeyCode::KEY_ENTER);
        let pointer = keys.contains(KeyCode::BTN_LEFT);
        if !keyboard && !pointer {
            continue;
        }
        {
            let mut active = active.lock().unwrap();
            if !active.insert(key.clone()) {
                continue;
            }
        }
        if keyboard {
            keyboards += 1;
        }
        spawn_reader(device, key, sender.clone(), Arc::clone(active));
    }
    if initial && keyboards == 0 {
        if denied > 0 {
            return Err(
                "keyboard access denied; allow read access to /dev/input (see Guide)".into(),
            );
        }
        return Err("no keyboard input devices found".into());
    }
    Ok(())
}

fn spawn_reader(
    mut device: Device,
    key: DeviceKey,
    sender: Sender<Captured>,
    active: Arc<Mutex<HashSet<DeviceKey>>>,
) {
    thread::spawn(move || {
        loop {
            let events = match device.fetch_events() {
                Ok(events) => events,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for event in events {
                if let EventSummary::Key(_, code, value) = event.destructure() {
                    if sender
                        .send(Captured::Key {
                            code: code.0,
                            value,
                        })
                        .is_err()
                    {
                        active.lock().unwrap().remove(&key);
                        return;
                    }
                }
            }
        }
        active.lock().unwrap().remove(&key);
    });
}

fn spawn_hotplug(sender: Sender<Captured>, active: Arc<Mutex<HashSet<DeviceKey>>>) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(1000));
        let _ = scan_devices(&sender, &active, false);
        if sender.send(Captured::Rescan).is_err() {
            break;
        }
    });
}

fn niri_initial_layout() -> Option<u32> {
    let socket = env::var_os("NIRI_SOCKET")?;
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.write_all(b"\"KeyboardLayouts\"\n").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let value: serde_json::Value = serde_json::from_str(&line).ok()?;
    value
        .pointer("/Ok/KeyboardLayouts/current_idx")?
        .as_u64()
        .map(|index| index as u32)
}

fn spawn_niri_events(socket: PathBuf, sender: Sender<Captured>) {
    thread::spawn(move || {
        let mut stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("Niri keyboard events unavailable: {error}");
                return;
            }
        };
        if let Err(error) = stream.write_all(b"\"EventStream\"\n") {
            eprintln!("Niri keyboard events unavailable: {error}");
            return;
        }
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let layout = value
                .pointer("/KeyboardLayoutSwitched/idx")
                .or_else(|| value.pointer("/KeyboardLayoutsChanged/keyboard_layouts/current_idx"))
                .and_then(serde_json::Value::as_u64);
            if let Some(index) = layout {
                if sender.send(Captured::Layout(index as u32)).is_err() {
                    break;
                }
            } else if value.get("WindowFocusChanged").is_some()
                && sender.send(Captured::Focus).is_err()
            {
                break;
            }
        }
    });
}

#[derive(Default)]
struct Probe {
    seat_global: Option<(u32, u32)>,
    manager_available: bool,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap: Option<(OwnedFd, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" && state.seat_global.is_none() {
                state.seat_global = Some((name, version));
            }
            if interface == "zwp_virtual_keyboard_manager_v1" {
                state.manager_available = true;
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            if state.keymap.is_none() {
                if let WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) = format {
                    state.keymap = Some((fd, size));
                }
            }
        }
    }
}

fn fetch_keymap() -> Result<xkb::Keymap, String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("Wayland connection failed: {error}"))?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    let registry = connection.display().get_registry(&qh, ());
    let mut probe = Probe::default();
    queue
        .roundtrip(&mut probe)
        .map_err(|error| format!("Wayland registry failed: {error}"))?;
    if !probe.manager_available {
        return Err("Wayland compositor does not support keyboard injection".into());
    }
    let Some((name, version)) = probe.seat_global else {
        return Err("Wayland seat is unavailable".into());
    };
    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), &qh, ());
    let keyboard = seat.get_keyboard(&qh, ());
    probe.seat = Some(seat);
    probe.keyboard = Some(keyboard);
    queue
        .flush()
        .map_err(|error| format!("Wayland flush failed: {error}"))?;

    let deadline = Instant::now() + Duration::from_millis(1200);
    while probe.keymap.is_none() && Instant::now() < deadline {
        if let Some(guard) = queue.prepare_read() {
            let mut pollfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(200) as i32;
            let ready = unsafe { libc::poll(&mut pollfd, 1, remaining.max(1)) };
            if ready > 0 {
                guard
                    .read()
                    .map_err(|error| format!("Wayland display read failed: {error}"))?;
            }
        }
        queue
            .dispatch_pending(&mut probe)
            .map_err(|error| format!("Wayland dispatch failed: {error}"))?;
        let _ = queue.flush();
    }

    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    if let Some((fd, _)) = probe.keymap.take() {
        let mut file = File::from(fd);
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("Wayland keymap seek failed: {error}"))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| format!("Wayland keymap read failed: {error}"))?;
        let text = std::str::from_utf8(bytes.strip_suffix(&[0]).unwrap_or(&bytes))
            .map_err(|_| "Wayland keymap is not UTF-8")?
            .to_owned();
        let keymap = xkb::Keymap::new_from_string(
            &context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or("Wayland keymap could not be compiled")?;
        let _ = CONFIGURED_KEYMAP.set(bytes);
        return Ok(keymap);
    }
    default_keymap(&context)
}

fn default_keymap(context: &xkb::Context) -> Result<xkb::Keymap, String> {
    let rules = env::var("XKB_DEFAULT_RULES").unwrap_or_default();
    let model = env::var("XKB_DEFAULT_MODEL").unwrap_or_else(|_| "pc105".into());
    let layout = env::var("XKB_DEFAULT_LAYOUT").unwrap_or_else(|_| "us".into());
    let variant = env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
    let options = env::var("XKB_DEFAULT_OPTIONS").ok();
    let keymap = xkb::Keymap::new_from_names(
        context,
        &rules,
        &model,
        &layout,
        &variant,
        options,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or("Wayland keyboard layout unavailable")?;
    let mut bytes = keymap
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        .into_bytes();
    bytes.push(0);
    let _ = CONFIGURED_KEYMAP.set(bytes);
    Ok(keymap)
}

fn special_key(code: u16) -> Option<Key> {
    match KeyCode(code) {
        KeyCode::KEY_LEFTSHIFT => Some(Key::ShiftLeft),
        KeyCode::KEY_RIGHTSHIFT => Some(Key::ShiftRight),
        KeyCode::KEY_BACKSPACE => Some(Key::Backspace),
        KeyCode::KEY_SPACE => Some(Key::Space),
        KeyCode::KEY_LEFTCTRL => Some(Key::ControlLeft),
        KeyCode::KEY_RIGHTCTRL => Some(Key::ControlRight),
        KeyCode::KEY_LEFTALT => Some(Key::Alt),
        KeyCode::KEY_RIGHTALT => Some(Key::AltGr),
        KeyCode::KEY_LEFTMETA => Some(Key::MetaLeft),
        KeyCode::KEY_RIGHTMETA => Some(Key::MetaRight),
        KeyCode::KEY_CAPSLOCK => Some(Key::CapsLock),
        _ => None,
    }
}

fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::Alt
            | Key::AltGr
            | Key::MetaLeft
            | Key::MetaRight
    )
}

fn apply_layout(state: &mut xkb::State, layout: u32) {
    let depressed = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
    let latched = state.serialize_mods(xkb::STATE_MODS_LATCHED);
    let locked = state.serialize_mods(xkb::STATE_MODS_LOCKED);
    state.update_mask(depressed, latched, locked, 0, 0, layout);
}

struct KeyDecoder {
    keymap: xkb::Keymap,
    state: xkb::State,
    layout: Option<u32>,
}

impl KeyDecoder {
    fn new(keymap: xkb::Keymap, layout: Option<u32>) -> Self {
        let layout = layout.filter(|&index| index < keymap.num_layouts());
        let mut state = xkb::State::new(&keymap);
        if let Some(index) = layout {
            apply_layout(&mut state, index);
        }
        Self {
            keymap,
            state,
            layout,
        }
    }

    fn set_layout(&mut self, layout: u32) {
        if layout < self.keymap.num_layouts() {
            self.layout = Some(layout);
            apply_layout(&mut self.state, layout);
        }
    }

    fn update_key(&mut self, keycode: xkb::Keycode, direction: xkb::KeyDirection) {
        self.state.update_key(keycode, direction);
        if let Some(layout) = self.layout {
            apply_layout(&mut self.state, layout);
        }
    }

    fn key_event(&mut self, code: u16, value: i32) -> Option<Event> {
        let keycode = xkb::Keycode::new(u32::from(code) + 8);
        let special = special_key(code);
        match value {
            0 => {
                self.update_key(keycode, xkb::KeyDirection::Up);
                match special {
                    Some(key) if is_modifier(key) || matches!(key, Key::Space) => Some(Event {
                        time: SystemTime::now(),
                        event_type: EventType::KeyRelease(key),
                        name: None,
                    }),
                    _ => None,
                }
            }
            1 => {
                if let Some(key) = special {
                    if matches!(key, Key::Space | Key::Backspace) {
                        self.update_key(keycode, xkb::KeyDirection::Down);
                        return Some(Event {
                            time: SystemTime::now(),
                            event_type: EventType::KeyPress(key),
                            name: None,
                        });
                    }
                    if is_modifier(key) || matches!(key, Key::CapsLock) {
                        self.update_key(keycode, xkb::KeyDirection::Down);
                        return Some(Event {
                            time: SystemTime::now(),
                            event_type: EventType::KeyPress(key),
                            name: None,
                        });
                    }
                }
                let text = self.state.key_get_utf8(keycode);
                self.update_key(keycode, xkb::KeyDirection::Down);
                Some(Event {
                    time: SystemTime::now(),
                    event_type: EventType::KeyPress(Key::Unknown(u32::from(code))),
                    name: Some(text),
                })
            }
            2 => {
                if let Some(key) = special {
                    return match key {
                        Key::Space | Key::Backspace => Some(Event {
                            time: SystemTime::now(),
                            event_type: EventType::KeyPress(key),
                            name: None,
                        }),
                        _ => None,
                    };
                }
                Some(Event {
                    time: SystemTime::now(),
                    event_type: EventType::KeyPress(Key::Unknown(u32::from(code))),
                    name: Some(self.state.key_get_utf8(keycode)),
                })
            }
            _ => None,
        }
    }
}

pub(super) fn replace(remove: usize, text: &str, paste: bool) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("Wayland input unavailable: {error}"))?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    let registry = connection.display().get_registry(&qh, ());
    let mut state = InjectState::default();
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland registry failed: {error}"))?;
    let Some((seat_name, seat_version)) = state.seat_global else {
        return Err("Wayland seat is unavailable".into());
    };
    let Some((manager_name, manager_version)) = state.manager_global else {
        return Err("Wayland compositor does not support keyboard injection".into());
    };
    let seat = registry.bind::<wl_seat::WlSeat, _, _>(seat_name, seat_version.min(9), &qh, ());
    let manager = registry.bind::<ZwpVirtualKeyboardManagerV1, _, _>(
        manager_name,
        manager_version.min(1),
        &qh,
        (),
    );
    let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland keyboard creation failed: {error}"))?;
    if paste {
        let keymap =
            configured_keymap().ok_or("Wayland keyboard layout is unavailable for paste")?;
        upload_keymap(&keyboard, &mut queue, &mut state, keymap)?;
        let mut keys = Vec::with_capacity(remove * 2);
        for _ in 0..remove {
            keys.extend([(KEY_BACKSPACE, 1), (KEY_BACKSPACE, 0)]);
        }
        send_keys(&keyboard, &mut queue, &mut state, &keys)?;
        // Upload the compositor's own keymap for shortcuts so GTK keeps its
        // accelerator lookup intact. Select the first group for Latin V and
        // restore the user's group immediately after the paste.
        let previous_layout = niri_initial_layout().unwrap_or(0);
        keyboard.modifiers(4, 0, 0, 0);
        send_keys(&keyboard, &mut queue, &mut state, &[(KEY_V, 1), (KEY_V, 0)])?;
        keyboard.modifiers(0, 0, 0, previous_layout);
        queue
            .roundtrip(&mut state)
            .map(|_| ())
            .map_err(|error| format!("Wayland modifier reset failed: {error}"))?;
    } else {
        let mut first = true;
        for segment in text_segments(text) {
            let (keymap, mapping) = text_keymap(&segment)?;
            upload_keymap(&keyboard, &mut queue, &mut state, keymap.as_bytes())?;
            let mut keys = Vec::new();
            if first {
                for _ in 0..remove {
                    keys.extend([(KEY_BACKSPACE, 1), (KEY_BACKSPACE, 0)]);
                }
                first = false;
            }
            for ch in segment.chars() {
                let code = mapping[&ch];
                keys.extend([(code, 1), (code, 0)]);
            }
            send_keys(&keyboard, &mut queue, &mut state, &keys)?;
        }
    }
    keyboard.destroy();
    let _ = queue.roundtrip(&mut state);
    Ok(())
}

#[derive(Default)]
struct InjectState {
    seat_global: Option<(u32, u32)>,
    manager_global: Option<(u32, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for InjectState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" && state.seat_global.is_none() {
                state.seat_global = Some((name, version));
            }
            if interface == "zwp_virtual_keyboard_manager_v1" {
                state.manager_global = Some((name, version));
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for InjectState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for InjectState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for InjectState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

const KEY_BACKSPACE: u16 = 14;
const KEY_V: u16 = 47;
const MAX_KEYCODE: u32 = 65;

// Ordered so even the first text key sits above physical Backspace (14).
// GTK drops a Backspace keysym when it is the highest defined keymap code.
const PRINTABLE_EVDEV: &[u16] = &[
    16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41,
    43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 57, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13,
];

fn upload_keymap(
    keyboard: &ZwpVirtualKeyboardV1,
    queue: &mut wayland_client::EventQueue<InjectState>,
    state: &mut InjectState,
    bytes: &[u8],
) -> Result<(), String> {
    let fd = unsafe { libc::memfd_create(c"wtype-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err("Cannot prepare Wayland keymap".into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut file = File::from(fd.try_clone().map_err(|error| error.to_string())?);
    file.write_all(bytes)
        .map_err(|error| format!("Cannot write Wayland keymap: {error}"))?;
    drop(file);
    keyboard.keymap(1, fd.as_fd(), bytes.len() as u32);
    queue
        .roundtrip(state)
        .map(|_| ())
        .map_err(|error| format!("Wayland keymap upload failed: {error}"))?;
    drop(fd);
    Ok(())
}

fn send_keys(
    keyboard: &ZwpVirtualKeyboardV1,
    queue: &mut wayland_client::EventQueue<InjectState>,
    state: &mut InjectState,
    keys: &[(u16, u32)],
) -> Result<(), String> {
    for &(code, press) in keys {
        keyboard.key(0, u32::from(code), press);
    }
    queue
        .roundtrip(state)
        .map(|_| ())
        .map_err(|error| format!("Wayland text insertion failed: {error}"))
}

fn text_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut seen = HashSet::new();
    for ch in text.chars() {
        if !seen.contains(&ch) && seen.len() == PRINTABLE_EVDEV.len() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
                seen.clear();
            }
        }
        seen.insert(ch);
        current.push(ch);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn text_keymap(segment: &str) -> Result<(String, HashMap<char, u16>), String> {
    let mut mapping = HashMap::new();
    for ch in segment.chars() {
        if !mapping.contains_key(&ch) {
            let Some(&code) = PRINTABLE_EVDEV.get(mapping.len()) else {
                return Err("Too many unique characters in one keymap segment".into());
            };
            mapping.insert(ch, code);
        }
    }
    let mut entries: Vec<(u16, String)> = mapping
        .iter()
        .map(|(&ch, &code)| keysym_name(ch).map(|name| (code, name)))
        .collect::<Result<_, _>>()?;
    entries.push((KEY_BACKSPACE, "BackSpace".into()));
    entries.sort_by_key(|(code, _)| *code);
    Ok((build_keymap(&entries), mapping))
}

fn keysym_name(ch: char) -> Result<String, String> {
    let keysym = xkb::Keysym::from_char(ch);
    if keysym == xkb::Keysym::NoSymbol {
        return Err(format!("Cannot map character {ch:?} to a key"));
    }
    Ok(xkb::keysym_get_name(keysym))
}

fn build_keymap(entries: &[(u16, String)]) -> String {
    let mut keymap = String::new();
    keymap.push_str("xkb_keymap {\n");
    keymap.push_str("xkb_keycodes \"(unnamed)\" {\n");
    keymap.push_str("minimum = 8;\n");
    keymap.push_str(&format!("maximum = {MAX_KEYCODE};\n"));
    for (code, _) in entries {
        keymap.push_str(&format!("<K{code}> = {};\n", *code + 8));
    }
    keymap.push_str("};\n");
    keymap.push_str("xkb_types \"(unnamed)\" { include \"complete\" };\n");
    keymap.push_str("xkb_compatibility \"(unnamed)\" { include \"complete\" };\n");
    keymap.push_str("xkb_symbols \"(unnamed)\" {\n");
    for (code, symbol) in entries {
        keymap.push_str(&format!("key <K{code}> {{ [ {symbol} ] }};\n"));
    }
    keymap.push_str("};\n");
    keymap.push_str("};\n");
    keymap.push('\0');
    keymap
}

enum ClipboardText {
    Empty,
    Text(String),
    NonText,
}

fn read_clipboard_text() -> Result<ClipboardText, String> {
    match paste::get_contents(ClipboardType::Regular, Seat::Unspecified, PasteMime::Text) {
        Ok((mut pipe, _)) => {
            let mut text = String::new();
            pipe.read_to_string(&mut text)
                .map_err(|error| format!("Cannot read clipboard: {error}"))?;
            Ok(ClipboardText::Text(text))
        }
        Err(PasteError::ClipboardEmpty | PasteError::NoSeats) => Ok(ClipboardText::Empty),
        Err(PasteError::NoMimeType) => Ok(ClipboardText::NonText),
        Err(error) => Err(format!("Cannot read clipboard: {error}")),
    }
}

pub(super) fn clipboard_text() -> Result<Option<String>, String> {
    match read_clipboard_text()? {
        ClipboardText::Text(text) => Ok(Some(text)),
        ClipboardText::Empty => Ok(None),
        ClipboardText::NonText => Err("clipboard does not contain text".into()),
    }
}

pub(super) fn set_clipboard_text(text: &str) -> Result<(), String> {
    Options::new()
        .copy(
            Source::Bytes(text.as_bytes().to_vec().into_boxed_slice()),
            CopyMime::Text,
        )
        .map_err(|error| format!("Cannot set clipboard: {error}"))
}

pub(super) enum ClipboardSnapshot {
    Empty,
    Text(String),
}

impl ClipboardSnapshot {
    pub(super) fn capture() -> Result<Self, String> {
        match read_clipboard_text()? {
            ClipboardText::Text(text) => Ok(Self::Text(text)),
            ClipboardText::Empty => Ok(Self::Empty),
            ClipboardText::NonText => {
                Err("Cannot preserve this clipboard format for multiline expansion".into())
            }
        }
    }

    pub(super) fn restore(&self) -> Result<(), String> {
        match self {
            Self::Empty => set_clipboard_text(""),
            Self::Text(text) => set_clipboard_text(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap_from_names(layout: &str, options: Option<&str>) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &context,
            "",
            "pc105",
            layout,
            "",
            options.map(str::to_owned),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap()
    }

    #[test]
    fn generated_keymap_types_unicode_and_punctuation() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let text = "a!Ж😀 я";
        let (keymap, mapping) = text_keymap(text).unwrap();
        let compiled = xkb::Keymap::new_from_string(
            &context,
            keymap,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let state = xkb::State::new(&compiled);
        for ch in text.chars() {
            let code = mapping[&ch];
            assert_eq!(
                state.key_get_utf8(xkb::Keycode::new(u32::from(code) + 8)),
                ch.to_string(),
                "character {ch:?}"
            );
        }
    }

    #[test]
    fn long_unique_text_is_split_into_bounded_keymaps() {
        let text: String = ('\u{400}'..'\u{440}').collect();
        let segments = text_segments(&text);
        assert!(segments.len() >= 2);
        assert_eq!(segments.concat(), text);
        for segment in segments {
            let mut unique = HashSet::new();
            for ch in segment.chars() {
                unique.insert(ch);
            }
            assert!(unique.len() <= PRINTABLE_EVDEV.len());
        }
    }

    #[test]
    fn decoder_honours_layouts_shift_and_backspace() {
        let keymap = keymap_from_names("us,ru", Some("grp:alt_shift_toggle"));
        let mut decoder = KeyDecoder::new(keymap, Some(1));
        let press_a = decoder.key_event(30, 1).unwrap();
        assert_eq!(press_a.name.as_deref(), Some("ф"));
        decoder.key_event(30, 0);
        decoder.set_layout(0);
        assert_eq!(decoder.key_event(30, 1).unwrap().name.as_deref(), Some("a"));
        decoder.key_event(30, 0);
        let shift = decoder.key_event(42, 1).unwrap();
        assert!(matches!(
            shift.event_type,
            EventType::KeyPress(Key::ShiftLeft)
        ));
        let exclaim = decoder.key_event(2, 1).unwrap();
        assert_eq!(exclaim.name.as_deref(), Some("!"));
        decoder.key_event(2, 0);
        decoder.key_event(42, 0);
        let space = decoder.key_event(57, 1).unwrap();
        assert!(matches!(space.event_type, EventType::KeyPress(Key::Space)));
        let backspace = decoder.key_event(14, 1).unwrap();
        assert!(matches!(
            backspace.event_type,
            EventType::KeyPress(Key::Backspace)
        ));
    }

    #[test]
    fn niri_layout_events_override_xkb_group_actions() {
        let keymap = keymap_from_names("us,ru", Some("grp:alt_shift_toggle"));
        let mut decoder = KeyDecoder::new(keymap, Some(0));
        decoder.key_event(56, 1); // Left Alt
        decoder.key_event(42, 1); // Left Shift toggles XKB group
        decoder.key_event(42, 0);
        decoder.key_event(56, 0);
        assert_eq!(decoder.key_event(30, 1).unwrap().name.as_deref(), Some("a"));
        decoder.key_event(30, 0);
        decoder.set_layout(1);
        assert_eq!(decoder.key_event(30, 1).unwrap().name.as_deref(), Some("ф"));
    }
}
