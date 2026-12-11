use std::ffi::c_void;
use std::fmt;

pub type Key = [u8; 4];
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Smc { key: Key, command: u8, code: u8 },
    Message(String),
}

impl Error {
    pub fn missing(&self) -> bool {
        matches!(self, Self::Smc { code: 0x84, .. })
    }

    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Smc {
                code: 0x82 | 0x86,
                ..
            }
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Smc { key, command, code } => {
                write!(
                    f,
                    "AppleSMC key {} (command {command}) returned 0x{code:02x}",
                    name(*key)
                )
            }
            Self::Message(message) => f.write_str(message),
        }
    }
}

pub fn name(key: Key) -> String {
    String::from_utf8_lossy(&key).into_owned()
}

pub fn message(text: impl Into<String>) -> Error {
    Error::Message(text.into())
}

#[derive(Clone, Copy)]
pub struct Value {
    pub key: Key,
    pub kind: Key,
    pub size: usize,
    pub data: [u8; 32],
}

pub trait Bus {
    fn read(&self, key: Key) -> Result<Value>;
    fn write(&self, value: Value) -> Result<()>;

    fn optional(&self, key: Key) -> Result<Option<Value>> {
        match self.read(key) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.missing() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

const PACKET_SIZE: usize = 80;
const SIZE_OFFSET: usize = 28;
const TYPE_OFFSET: usize = 32;
const RESULT_OFFSET: usize = 40;
const COMMAND_OFFSET: usize = 42;
const DATA_OFFSET: usize = 48;
const KEY_INFO: u8 = 9;
const READ: u8 = 5;
const WRITE: u8 = 6;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const std::ffi::c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const c_void,
        input_size: usize,
        output: *mut c_void,
        output_size: *mut usize,
    ) -> i32;
}

unsafe extern "C" {
    static mach_task_self_: u32;
}

pub struct Smc(u32);

impl Smc {
    pub fn open() -> Result<Self> {
        // IOServiceGetMatchingService consumes the matching dictionary.
        let service = unsafe {
            let matching = IOServiceMatching(c"AppleSMC".as_ptr());
            if matching.is_null() {
                return Err(message(
                    "IOKit could not create an AppleSMC matching dictionary",
                ));
            }
            IOServiceGetMatchingService(0, matching)
        };
        if service == 0 {
            return Err(message(
                "AppleSMC is not visible to this process (sandbox, VM, or unsupported Mac)",
            ));
        }
        let mut connection = 0;
        let status = unsafe {
            let status = IOServiceOpen(service, mach_task_self_, 0, &mut connection);
            IOObjectRelease(service);
            status
        };
        if status != 0 {
            let hint = if status as u32 == 0xe00002e2 {
                " (not permitted; run from Terminal if this process is sandboxed)"
            } else {
                ""
            };
            return Err(message(format!(
                "IOServiceOpen(AppleSMC) failed with IOKit 0x{:08x}{hint}",
                status as u32
            )));
        }
        Ok(Self(connection))
    }

    fn call(&self, key: Key, command: u8, size: usize, data: &[u8]) -> Result<[u8; PACKET_SIZE]> {
        // The kernel ABI uses native-endian integers and a FourCC packed as a u32.
        let mut input = [0u8; PACKET_SIZE];
        input[..4].copy_from_slice(&u32::from_be_bytes(key).to_ne_bytes());
        input[SIZE_OFFSET..SIZE_OFFSET + 4].copy_from_slice(&(size as u32).to_ne_bytes());
        input[COMMAND_OFFSET] = command;
        input[DATA_OFFSET..DATA_OFFSET + data.len()].copy_from_slice(data);
        let mut output = [0u8; PACKET_SIZE];
        let mut output_size = output.len();
        let status = unsafe {
            IOConnectCallStructMethod(
                self.0,
                2,
                input.as_ptr().cast(),
                input.len(),
                output.as_mut_ptr().cast(),
                &mut output_size,
            )
        };
        if status != 0 {
            return Err(message(format!(
                "AppleSMC key {} (command {command}) failed with IOKit 0x{:08x}",
                name(key),
                status as u32
            )));
        }
        if output_size != PACKET_SIZE {
            return Err(message(format!(
                "AppleSMC returned {output_size} bytes instead of {PACKET_SIZE}"
            )));
        }
        let code = output[RESULT_OFFSET];
        if code != 0 {
            return Err(Error::Smc { key, command, code });
        }
        Ok(output)
    }
}

impl Bus for Smc {
    fn read(&self, key: Key) -> Result<Value> {
        let info = self.call(key, KEY_INFO, 0, &[])?;
        let size =
            u32::from_ne_bytes(info[SIZE_OFFSET..SIZE_OFFSET + 4].try_into().unwrap()) as usize;
        if !(1..=32).contains(&size) {
            return Err(message(format!(
                "AppleSMC key {} has invalid length {size}",
                name(key)
            )));
        }
        let kind = u32::from_ne_bytes(info[TYPE_OFFSET..TYPE_OFFSET + 4].try_into().unwrap())
            .to_be_bytes();
        let output = self.call(key, READ, size, &[])?;
        Ok(Value {
            key,
            kind,
            size,
            data: output[DATA_OFFSET..].try_into().unwrap(),
        })
    }

    fn write(&self, value: Value) -> Result<()> {
        self.call(value.key, WRITE, value.size, &value.data[..value.size])?;
        Ok(())
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        unsafe { IOServiceClose(self.0) };
    }
}
