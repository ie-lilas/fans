use std::collections::VecDeque;
use std::env;
use std::ffi::{CString, c_char};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{BUSY, fan_id, install_signal_handlers, lock_writes, output, stop_signal};
use crate::fan::{self, Fan, Replacement, Session, Speed, Target};
use crate::smc::{Bus, Error, Result, Smc, message};

pub const WORKER_ARG: &str = "--background-worker";
const SOCKET_PATH: &str = "/var/run/fans-control.sock";
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const FIRMWARE_HANDOFF: Duration = Duration::from_secs(5);
const SET_REQUEST: [u8; 2] = [2, 0];

#[derive(Clone, Copy)]
struct Setting {
    fan: Option<u8>,
    speed: Speed,
    seconds: u32,
}

enum Request {
    Auto(Option<u8>),
    Set(Setting),
}

enum Update {
    Accepted,
    NoWorker,
    LegacyWorker,
}

unsafe extern "C" {
    fn setsid() -> i32;
    fn getpeereid(socket: i32, user: *mut u32, group: *mut u32) -> i32;
    fn syslog(priority: i32, format: *const c_char, ...);
}

fn ipc_error(error: io::Error) -> crate::smc::Error {
    message(format!("background fan control: {error}"))
}

fn log_error(error: Error) {
    if let Ok(error) = CString::new(error.to_string()) {
        unsafe { syslog(3, c"fans: %s".as_ptr(), error.as_ptr()) };
    }
}

fn check_reply(mut reply: impl BufRead) -> Result<bool> {
    let mut line = String::new();
    match reply.read_line(&mut line) {
        Ok(0) => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(false),
        Err(error) => return Err(ipc_error(error)),
    }
    match line.trim_end() {
        "OK" => Ok(true),
        response => Err(message(response)),
    }
}

pub fn set(fan: Option<u8>, speed: Speed, seconds: u32) -> Result<()> {
    let setting = Setting {
        fan,
        speed,
        seconds,
    };
    for attempt in 0..2 {
        match update_running(setting)? {
            Update::Accepted => return Ok(()),
            Update::NoWorker => {}
            Update::LegacyWorker => {
                // The previous release only understands auto requests.
                let bus = Smc::open()?;
                let fans = fan::discover(&bus)?;
                fan::prepare_targets(&bus, fan::select(&fans, fan)?, speed)?;
                automatic(None)?;
            }
        }
        match start(setting) {
            Err(Error::Message(detail)) if detail == BUSY && attempt == 0 => continue,
            outcome => return outcome,
        }
    }
    unreachable!()
}

fn start(setting: Setting) -> Result<()> {
    let program = env::current_exe().map_err(ipc_error)?;
    let mut child = Command::new(program);
    child
        .arg(WORKER_ARG)
        .arg(
            setting
                .fan
                .map_or_else(|| "all".into(), |id| id.to_string()),
        )
        .arg(setting.speed.to_string())
        .arg(setting.seconds.to_string())
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    // Detach before exec so closing the invoking terminal cannot hang up the worker.
    unsafe {
        child.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut worker = child.spawn().map_err(ipc_error)?;
    let ack = worker.stdout.take().expect("piped worker stdout");
    match check_reply(BufReader::new(ack)) {
        Ok(true) => Ok(()),
        result => {
            let _ = worker.wait();
            result.and_then(|_| Err(message("the background controller closed without a reply")))
        }
    }
}

fn connect() -> Result<Option<UnixStream>> {
    let stream = match UnixStream::connect(SOCKET_PATH) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(ipc_error(error)),
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(ipc_error)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .map_err(ipc_error)?;
    Ok(Some(stream))
}

fn send_request(stream: &mut UnixStream, request: &[u8]) -> Result<bool> {
    match stream.write_all(request) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(ipc_error(error)),
    }
}

fn update_running(setting: Setting) -> Result<Update> {
    let Some(stream) = connect()? else {
        return Ok(Update::NoWorker);
    };
    send_setting(stream, setting)
}

fn send_setting(mut stream: UnixStream, setting: Setting) -> Result<Update> {
    if !send_request(&mut stream, &SET_REQUEST)? {
        return Ok(Update::NoWorker);
    }
    let mut stream = BufReader::new(stream);
    match check_reply(&mut stream) {
        Ok(true) => {}
        Ok(false) => return Ok(Update::NoWorker),
        Err(Error::Message(detail))
            if detail == io::Error::from(io::ErrorKind::InvalidData).to_string() =>
        {
            return Ok(Update::LegacyWorker);
        }
        Err(error) => return Err(error),
    }
    let fan = setting
        .fan
        .map_or_else(|| "all".into(), |id| id.to_string());
    let body = format!("{fan} {} {}\n", setting.speed, setting.seconds);
    if send_request(stream.get_mut(), body.as_bytes())? && check_reply(stream)? {
        Ok(Update::Accepted)
    } else {
        Ok(Update::NoWorker)
    }
}

pub fn automatic(fan: Option<u8>) -> Result<bool> {
    let Some(mut stream) = connect()? else {
        return Ok(false);
    };
    let request = match fan {
        Some(id) => [1, id],
        None => [0, 0],
    };
    if send_request(&mut stream, &request)? {
        check_reply(BufReader::new(stream))
    } else {
        Ok(false)
    }
}

// This path is managed only by the process that holds the existing write lock.
struct ControlSocket<'a> {
    path: &'a Path,
    listener: UnixListener,
}

impl<'a> ControlSocket<'a> {
    fn bind(path: &'a Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_type().is_socket()
                    && metadata.uid() == unsafe { super::geteuid() } =>
            {
                fs::remove_file(path).map_err(ipc_error)?;
            }
            Ok(_) => return Err(message(format!("unexpected file at {}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ipc_error(error)),
        }
        let socket = Self {
            path,
            listener: UnixListener::bind(path).map_err(ipc_error)?,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(ipc_error)?;
        socket.listener.set_nonblocking(true).map_err(ipc_error)?;
        Ok(socket)
    }
}

impl Drop for ControlSocket<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path);
    }
}

fn request(stream: &mut UnixStream) -> io::Result<Request> {
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Production listeners are started only after acquiring the root-only lock.
    if uid != unsafe { super::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    read_request(stream)
}

fn read_request(stream: &mut UnixStream) -> io::Result<Request> {
    let mut command = [0; 2];
    stream.read_exact(&mut command)?;
    match command {
        [0, 0] => Ok(Request::Auto(None)),
        [1, fan] => Ok(Request::Auto(Some(fan))),
        SET_REQUEST => {
            writeln!(stream, "OK")?;
            let mut line = String::new();
            BufReader::new(stream.take(512)).read_line(&mut line)?;
            let mut fields = line.split_whitespace();
            let (Some(fan), Some(speed), Some(seconds), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            if !line.ends_with('\n') {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Request::Set(Setting {
                fan: fan_id(fan)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
                speed: speed
                    .parse()
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
                seconds: seconds
                    .parse()
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            }))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

enum Pending {
    Auto(Option<u8>, UnixStream),
    Set(Setting, Vec<Target>),
}

struct Controller<'a, B> {
    bus: &'a B,
    fans: &'a [Fan],
    listener: &'a UnixListener,
    pending: VecDeque<Pending>,
}

impl<'a, B: Bus> Controller<'a, B> {
    fn new(bus: &'a B, fans: &'a [Fan], listener: &'a UnixListener) -> Self {
        Self {
            bus,
            fans,
            listener,
            pending: VecDeque::new(),
        }
    }

    // Admit requests during firmware polls as well as while holding a stable target.
    fn poll(&mut self) -> Result<()> {
        let mut stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(ipc_error(error)),
        };
        match request(&mut stream) {
            Ok(Request::Auto(id)) => self.pending.push_back(Pending::Auto(id, stream)),
            Ok(Request::Set(setting)) => {
                match fan::select(self.fans, setting.fan)
                    .and_then(|selected| fan::prepare_targets(self.bus, selected, setting.speed))
                {
                    Ok(targets) if writeln!(stream, "OK").is_ok() => {
                        self.pending.push_back(Pending::Set(setting, targets));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let _ = writeln!(stream, "{error}");
                    }
                }
            }
            Err(error) => {
                let _ = writeln!(stream, "{error}");
            }
        }
        Ok(())
    }

    fn cancelled(&mut self) -> bool {
        if stop_signal() != 0 {
            return true;
        }
        if let Err(error) = self.poll() {
            log_error(error);
            return true;
        }
        false
    }
}

fn run_session<B: Bus>(
    session: &mut Session<'_, B>,
    controller: &mut Controller<'_, B>,
    mut setting: Setting,
) -> Result<Option<UnixStream>> {
    let mut start = Instant::now();
    let duration_for = |setting: Setting| {
        (setting.seconds != 0).then(|| Duration::from_secs(u64::from(setting.seconds)))
    };
    let mut duration = duration_for(setting);
    let mut last_check = None;
    let mut last_reapply: Option<Instant> = None;
    let fans = controller.fans;
    while stop_signal() == 0 {
        controller.poll()?;
        if let Some(pending) = controller.pending.pop_front() {
            match pending {
                Pending::Auto(id, mut stream) => {
                    match fan::select(fans, id)
                        .and_then(|selected| session.release(selected, id.is_none()))
                    {
                        Ok(true) if controller.pending.is_empty() => return Ok(Some(stream)),
                        Ok(_) => {
                            let _ = writeln!(stream, "OK");
                        }
                        Err(error) => {
                            let _ = writeln!(stream, "{error}");
                        }
                    }
                }
                Pending::Set(next, targets) => {
                    let selected = fan::select(fans, next.fan)?;
                    if let Err(error) = session.validate_selected(selected) {
                        log_error(error);
                    } else {
                        match session.replace(fans, targets, || controller.cancelled())? {
                            Replacement::Applied => {
                                setting = next;
                                duration = duration_for(setting);
                                start = Instant::now();
                                last_check = None;
                                last_reapply = None;
                            }
                            Replacement::KeptPrevious(error) => log_error(error),
                            Replacement::Stopped => return Ok(None),
                        }
                    }
                }
            }
            continue;
        }
        if duration.is_some_and(|duration| start.elapsed() >= duration) {
            return Ok(None);
        }
        if last_check.is_none_or(|check: Instant| check.elapsed() >= Duration::from_secs(1)) {
            if let Err(error) = session.verify() {
                // Reacquire a permanent target after a transient handoff without
                // repeatedly contesting firmware that keeps taking control back.
                if duration.is_some()
                    || last_reapply
                        .is_some_and(|attempt| attempt.elapsed() < Duration::from_secs(10))
                {
                    return Err(error);
                }
                if !session.reapply(fans, setting.speed, || controller.cancelled())? {
                    return Ok(None);
                }
                last_reapply = Some(Instant::now());
            }
            last_check = Some(Instant::now());
        }
        thread::sleep(duration.map_or(POLL_INTERVAL, |duration| {
            POLL_INTERVAL.min(duration.saturating_sub(start.elapsed()))
        }));
    }
    Ok(None)
}

fn serve(fan: Option<u8>, speed: Speed, seconds: u32, acknowledged: &mut bool) -> Result<()> {
    let lock = lock_writes()?;
    let bus = Smc::open()?;
    let fans = fan::discover(&bus)?;
    let mut session = Session::new(&bus);
    let mut targets = session.prepare(fan::select(&fans, fan)?, speed)?;
    let mut setting = Setting {
        fan,
        speed,
        seconds,
    };
    let socket = ControlSocket::bind(Path::new(SOCKET_PATH))?;
    let mut controller = Controller::new(&bus, &fans, &socket.listener);
    // Allow the thermal manager to observe Ftst being cleared by a previous
    // worker before starting another override. The caller does not wait here.
    let handoff_delay = if bus.optional(fan::TEST)?.is_some() {
        lock.metadata()
            .and_then(|info| info.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map_or(Duration::ZERO, |elapsed| {
                FIRMWARE_HANDOFF.saturating_sub(elapsed)
            })
    } else {
        Duration::ZERO
    };
    install_signal_handlers()?;
    // Reply after validating the request and taking ownership, before any SMC writes.
    output("OK")?;
    *acknowledged = true;

    let operation = (|| {
        let handoff = Instant::now();
        while !controller.cancelled() {
            let remaining = handoff_delay.saturating_sub(handoff.elapsed());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
        while matches!(controller.pending.front(), Some(Pending::Set(..))) {
            if let Some(Pending::Set(next, planned)) = controller.pending.pop_front() {
                if let Err(error) = session.validate_selected(fan::select(&fans, next.fan)?) {
                    log_error(error);
                } else {
                    setting = next;
                    targets = planned;
                }
            }
        }
        if !session.apply(&fans, targets, || controller.cancelled())? {
            return Ok(None);
        }
        run_session(&mut session, &mut controller, setting)
    })();
    let cleanup = session.finish();
    let _ = lock.set_modified(SystemTime::now());
    drop(socket);
    drop(lock);
    match (operation, cleanup) {
        (Ok(Some(mut stream)), Ok(())) => {
            let _ = writeln!(stream, "OK");
            Ok(())
        }
        (Ok(None), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup)) => Err(message(format!("{cleanup}; run sudo fans auto"))),
        (Err(error), Err(cleanup)) => {
            Err(message(format!("{error}; {cleanup}; run sudo fans auto")))
        }
    }
}

pub fn worker(fan: &str, speed: &str, time: &str) -> ExitCode {
    let mut acknowledged = false;
    let result = (|| {
        let fan = fan_id(fan).map_err(message)?;
        let speed = speed.parse().map_err(message)?;
        let seconds = time
            .parse::<u32>()
            .map_err(|error| message(error.to_string()))?;
        serve(fan, speed, seconds, &mut acknowledged)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if acknowledged {
                log_error(error);
            } else {
                let _ = output(&error.to_string());
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fan::tests::SimulatedSmc;

    #[test]
    fn set_request_transmits_speed_selection_and_duration() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let reader = thread::spawn(move || read_request(&mut server).unwrap());
        client.write_all(&SET_REQUEST).unwrap();
        assert!(check_reply(BufReader::new(&mut client)).unwrap());
        client.write_all(b"1 60% 0\n").unwrap();
        let Request::Set(setting) = reader.join().unwrap() else {
            panic!("expected a set request");
        };
        assert_eq!(setting.fan, Some(1));
        assert_eq!(setting.speed, Speed::Percent(60.0));
        assert_eq!(setting.seconds, 0);
    }

    #[test]
    fn timed_background_session_restores_automatic_control() {
        let path = env::temp_dir().join(format!("fans-timer-{}.sock", std::process::id()));
        let socket = ControlSocket::bind(&path).unwrap();
        let bus = SimulatedSmc::two_fans();
        let fans = fan::discover(&bus).unwrap();
        let mut session = Session::new(&bus);
        let speed = Speed::Rpm(3200);
        let targets = session.prepare(&fans[..1], speed).unwrap();
        assert!(session.apply(&fans, targets, || false).unwrap());
        assert!(
            run_session(
                &mut session,
                &mut Controller::new(&bus, &fans, &socket.listener),
                Setting {
                    fan: Some(0),
                    speed,
                    seconds: 1
                }
            )
            .unwrap()
            .is_none()
        );
        session.finish().unwrap();
        assert_eq!(bus.read(*b"F0md").unwrap().data[0], 0);
    }

    #[test]
    fn replacing_a_timed_session_uses_the_new_duration() {
        let path = env::temp_dir().join(format!("fans-replace-{}.sock", std::process::id()));
        let socket = ControlSocket::bind(&path).unwrap();
        let bus = SimulatedSmc::two_fans();
        let fans = fan::discover(&bus).unwrap();
        let mut session = Session::new(&bus);
        let previous = Setting {
            fan: None,
            speed: Speed::Rpm(3000),
            seconds: 1,
        };
        let next = Setting {
            fan: None,
            speed: Speed::Rpm(3500),
            seconds: 2,
        };
        let targets = session.prepare(&fans, previous.speed).unwrap();
        assert!(session.apply(&fans, targets, || false).unwrap());
        let mut controller = Controller::new(&bus, &fans, &socket.listener);
        let start = Instant::now();
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                let connect = || {
                    let stream = UnixStream::connect(&path).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    stream
                };
                let invalid = Setting { speed: Speed::Percent(1.0), ..next };
                assert!(matches!(send_setting(connect(), invalid), Err(Error::Message(detail)) if detail.contains("within")));
                assert!(matches!(send_setting(connect(), next).unwrap(), Update::Accepted));
            });
            assert!(
                run_session(&mut session, &mut controller, previous)
                    .unwrap()
                    .is_none()
            );
            client.join().unwrap();
        });
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert_eq!(
            &bus.read(*b"F0Tg").unwrap().data[..4],
            &3500.0f32.to_le_bytes()
        );
        session.finish().unwrap();
        assert_eq!(bus.read(*b"F0md").unwrap().data[0], 0);
    }
}
