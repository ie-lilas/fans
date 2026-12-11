use std::fmt;
use std::io::Write;
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

use crate::smc::{Bus, Key, Result, Value, message, name};

const FORCE: Key = *b"FS! ";
pub const TEST: Key = *b"Ftst";
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Speed {
    Rpm(u16),
    Min,
    Max,
    Percent(f64),
}

impl FromStr for Speed {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        match text {
            "min" => Ok(Self::Min),
            "max" => Ok(Self::Max),
            _ => match text.strip_suffix('%') {
                Some(percent) => percent
                    .parse::<f64>()
                    .ok()
                    .filter(|&percent| percent > 0.0 && percent <= 100.0)
                    .map(Self::Percent)
                    .ok_or_else(|| "percentage must be greater than 0 and at most 100".into()),
                None => text
                    .parse::<u16>()
                    .ok()
                    .filter(|&rpm| rpm > 0)
                    .map(Self::Rpm)
                    .ok_or_else(|| "speed must be a positive integer RPM up to 65535, min, max, or a percentage".into()),
            },
        }
    }
}

impl fmt::Display for Speed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpm(rpm) => write!(f, "{rpm}"),
            Self::Min => f.write_str("min"),
            Self::Max => f.write_str("max"),
            Self::Percent(percent) => write!(f, "{percent}%"),
        }
    }
}

#[derive(Clone, Copy)]
enum ModeKey {
    Individual(Key),
    Mask(u16),
}

#[derive(Clone, Copy)]
pub struct Fan {
    id: u8,
    mode_key: Option<ModeKey>,
}

fn fan_key(id: u8, suffix: [u8; 2]) -> Key {
    let digit = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"[usize::from(id)];
    [b'F', digit, suffix[0], suffix[1]]
}

fn wrong_type(value: Value) -> crate::smc::Error {
    message(format!(
        "AppleSMC key {} has type {} and length {}",
        name(value.key),
        name(value.kind),
        value.size
    ))
}

fn byte(value: Value) -> Result<u8> {
    match (&value.kind, value.size) {
        (b"ui8 " | b"flag", 1) => Ok(value.data[0]),
        _ => Err(wrong_type(value)),
    }
}

fn mask(value: Value) -> Result<u16> {
    match (&value.kind, value.size) {
        (b"ui16", 2) => Ok(u16::from_be_bytes([value.data[0], value.data[1]])),
        _ => Err(wrong_type(value)),
    }
}

fn rpm(value: Value) -> Result<f32> {
    let rpm = match (&value.kind, value.size) {
        (b"flt ", 4) => f32::from_le_bytes(value.data[..4].try_into().unwrap()),
        (b"fpe2", 2) => f32::from(u16::from_be_bytes([value.data[0], value.data[1]])) / 4.0,
        _ => return Err(wrong_type(value)),
    };
    if rpm.is_finite() && rpm >= 0.0 {
        Ok(rpm)
    } else {
        Err(message(format!(
            "AppleSMC key {} returned invalid RPM {rpm}",
            name(value.key)
        )))
    }
}

fn encode_rpm(mut value: Value, target: f32, min: f32, max: f32) -> Result<Value> {
    match (&value.kind, value.size) {
        (b"flt ", 4) => value.data[..4].copy_from_slice(&target.to_le_bytes()),
        (b"fpe2", 2) => {
            let low = (min * 4.0).ceil().max(1.0);
            let high = (max * 4.0).floor().min(f32::from(u16::MAX));
            if low > high || target * 4.0 > f32::from(u16::MAX) {
                return Err(message("RPM exceeds fpe2 capacity"));
            }
            let raw = (target * 4.0).round().clamp(low, high) as u16;
            value.data[..2].copy_from_slice(&raw.to_be_bytes());
        }
        _ => return Err(wrong_type(value)),
    }
    Ok(value)
}

pub fn discover(bus: &impl Bus) -> Result<Vec<Fan>> {
    let count = bus.optional(*b"FNum")?.map(byte).transpose()?.unwrap_or(0);
    if count > 36 {
        return Err(message(format!(
            "AppleSMC reported an unsupported fan count of {count}"
        )));
    }
    (0..count)
        .map(|id| {
            let mut mode_key = None;
            for suffix in [*b"md", *b"Md"] {
                let key = fan_key(id, suffix);
                if bus.optional(key)?.is_some() {
                    mode_key = Some(ModeKey::Individual(key));
                    break;
                }
            }
            if mode_key.is_none() && id < 16 && bus.optional(FORCE)?.is_some() {
                mode_key = Some(ModeKey::Mask(1 << id));
            }
            Ok(Fan { id, mode_key })
        })
        .collect()
}

impl Fan {
    fn mode(&self, bus: &impl Bus) -> Result<Option<u8>> {
        match self.mode_key {
            Some(ModeKey::Individual(key)) => Ok(Some(byte(bus.read(key)?)?)),
            Some(ModeKey::Mask(bit)) => Ok(Some(u8::from(mask(bus.read(FORCE)?)? & bit != 0))),
            None => Ok(None),
        }
    }

    fn mode_required(&self, bus: &impl Bus) -> Result<u8> {
        self.mode(bus)?
            .ok_or_else(|| message(format!("fan {} has no supported mode key", self.id)))
    }

    fn write_mode(&self, bus: &impl Bus, manual: bool) -> Result<()> {
        match self.mode_key {
            Some(ModeKey::Individual(key)) => {
                let mut value = bus.read(key)?;
                byte(value)?;
                value.data[0] = u8::from(manual);
                bus.write(value)
            }
            Some(ModeKey::Mask(bit)) => {
                let mut value = bus.read(FORCE)?;
                let current = mask(value)?;
                let updated = if manual {
                    current | bit
                } else {
                    current & !bit
                };
                value.data[..2].copy_from_slice(&updated.to_be_bytes());
                bus.write(value)
            }
            None => Err(message(format!(
                "fan {} has no supported mode key",
                self.id
            ))),
        }
    }

    fn automatic(&self, bus: &impl Bus) -> Result<()> {
        if matches!(self.mode_required(bus)?, 0 | 3) {
            return Ok(());
        }
        self.write_mode(bus, false)?;
        if wait_for(Duration::from_secs(2), || {
            Ok(matches!(self.mode_required(bus)?, 0 | 3))
        })? {
            Ok(())
        } else {
            Err(message(format!(
                "fan {} did not return to automatic control",
                self.id
            )))
        }
    }
}

pub fn select(fans: &[Fan], id: Option<u8>) -> Result<&[Fan]> {
    if fans.is_empty() {
        return Err(message("AppleSMC reports no fans"));
    }
    match id {
        Some(id) => fans.get(usize::from(id)..=usize::from(id)).ok_or_else(|| {
            message(format!(
                "fan {id} does not exist (valid indices: 0–{})",
                fans.len() - 1
            ))
        }),
        None => Ok(fans),
    }
}

pub fn status(bus: &impl Bus, fans: &[Fan], output: &mut impl Write) -> Result<()> {
    fn display_rpm(value: Option<f32>) -> String {
        value.map_or_else(|| "—".into(), |value| format!("{value:.1}"))
    }

    if fans.is_empty() {
        return writeln!(output, "AppleSMC reports no fans")
            .map_err(|error| message(error.to_string()));
    }
    writeln!(
        output,
        "{:<4} {:>10} {:>10} {:>10} {:>10}  MODE",
        "FAN", "RPM", "TARGET", "MIN", "MAX"
    )
    .map_err(|error| message(error.to_string()))?;
    for fan in fans {
        let field = |suffix| -> Result<String> {
            Ok(display_rpm(
                bus.optional(fan_key(fan.id, suffix))?
                    .map(rpm)
                    .transpose()?,
            ))
        };
        let mode = match fan.mode(bus)? {
            Some(0) => "auto".into(),
            Some(1) => "manual".into(),
            Some(3) => "system".into(),
            Some(raw) => format!("unknown ({raw})"),
            None => "unavailable".into(),
        };
        writeln!(
            output,
            "{:<4} {:>10} {:>10} {:>10} {:>10}  {mode}",
            fan.id,
            field(*b"Ac")?,
            field(*b"Tg")?,
            field(*b"Mn")?,
            field(*b"Mx")?,
        )
        .map_err(|error| message(error.to_string()))?;
    }
    Ok(())
}

fn wait_for(timeout: Duration, mut condition: impl FnMut() -> Result<bool>) -> Result<bool> {
    let start = Instant::now();
    loop {
        if condition()? {
            return Ok(true);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

fn clear_test_flag(bus: &impl Bus) -> Result<()> {
    if let Some(mut value) = bus.optional(TEST)? {
        if byte(value)? != 0 {
            value.data[0] = 0;
            bus.write(value)?;
            if !wait_for(Duration::from_secs(2), || Ok(byte(bus.read(TEST)?)? == 0))? {
                return Err(message("AppleSMC did not clear the Ftst diagnostic flag"));
            }
        }
    }
    Ok(())
}

pub fn automatic(bus: &impl Bus, fans: &[Fan], clear_flag: bool) -> Result<()> {
    let mut errors = Vec::new();
    for fan in fans {
        if let Err(error) = fan.automatic(bus) {
            errors.push(format!("fan {}: {error}", fan.id));
        }
    }
    if clear_flag {
        if let Err(error) = clear_test_flag(bus) {
            errors.push(format!("Ftst: {error}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(message(format!(
            "automatic control could not be verified ({})",
            errors.join(", ")
        )))
    }
}

pub struct Session<'a, B: Bus> {
    bus: &'a B,
    changed: Vec<Target>,
    enabled_test: bool,
}

#[derive(Clone, Copy)]
pub struct Target {
    fan: Fan,
    value: Value,
}

pub enum Replacement {
    Applied,
    KeptPrevious(crate::smc::Error),
    Stopped,
}

impl Target {
    fn confirmed(self, bus: &impl Bus) -> Result<bool> {
        if self.fan.mode_required(bus)? != 1 {
            return Ok(false);
        }
        let actual = rpm(bus.read(self.value.key)?)?;
        let expected = rpm(self.value)?;
        // Float targets may be rounded to whole RPM by firmware.
        let tolerance = if self.value.kind == *b"flt " {
            0.5
        } else {
            0.0
        };
        Ok((actual - expected).abs() <= tolerance)
    }
}

pub fn prepare_targets(bus: &impl Bus, fans: &[Fan], speed: Speed) -> Result<Vec<Target>> {
    fans.iter()
        .map(|fan| {
            let min = rpm(bus.read(fan_key(fan.id, *b"Mn"))?)?;
            let max = rpm(bus.read(fan_key(fan.id, *b"Mx"))?)?;
            if !(max > 0.0 && min <= max) {
                return Err(message(format!(
                    "fan {} has invalid RPM limits {min}–{max}",
                    fan.id
                )));
            }
            let target = match speed {
                Speed::Rpm(rpm) => f32::from(rpm),
                Speed::Min => min,
                Speed::Max => max,
                Speed::Percent(percent) => (f64::from(max) * (percent / 100.0)) as f32,
            };
            if target <= 0.0 || !(min..=max).contains(&target) {
                return Err(message(format!(
                    "fan {} target {target} RPM must be positive and within {min}–{max} RPM",
                    fan.id
                )));
            }
            Ok(Target {
                fan: *fan,
                value: encode_rpm(bus.read(fan_key(fan.id, *b"Tg"))?, target, min, max)?,
            })
        })
        .collect()
}

impl<'a, B: Bus> Session<'a, B> {
    pub fn new(bus: &'a B) -> Self {
        Self {
            bus,
            changed: Vec::new(),
            enabled_test: false,
        }
    }

    pub fn prepare(&self, selected: &[Fan], speed: Speed) -> Result<Vec<Target>> {
        self.validate_selected(selected)?;
        prepare_targets(self.bus, selected, speed)
    }

    pub fn validate_selected(&self, selected: &[Fan]) -> Result<()> {
        if !self.enabled_test && self.bus.optional(TEST)?.map(byte).transpose()?.unwrap_or(0) != 0 {
            return Err(message("Ftst is already active; use fans auto to clear it"));
        }
        // Validate every fan before changing any of them.
        for fan in selected {
            let mode = fan.mode_required(self.bus)?;
            let already_controlled = self.changed.iter().any(|target| target.fan.id == fan.id);
            if !(matches!(mode, 0 | 3) || mode == 1 && already_controlled) {
                return Err(message(format!(
                    "fan {} is controlled by another program or in an unknown mode",
                    fan.id
                )));
            }
        }
        Ok(())
    }

    pub fn apply(
        &mut self,
        all: &[Fan],
        targets: Vec<Target>,
        mut stopped: impl FnMut() -> bool,
    ) -> Result<bool> {
        for target in targets {
            let fan = target.fan;
            if stopped() {
                return Ok(false);
            }
            // Track before a mode write, including an ambiguous transport failure.
            let mode = if let Some(previous) =
                self.changed.iter_mut().find(|item| item.fan.id == fan.id)
            {
                *previous = target;
                fan.mode_required(self.bus)?
            } else {
                self.changed.push(target);
                0
            };
            match if mode == 1 {
                Ok(())
            } else {
                fan.write_mode(self.bus, true)
            } {
                Ok(()) => {}
                Err(error) if error.busy() && fan.mode_required(self.bus)? == 3 => {
                    self.unlock(all, error)?;
                    let mut accepted = false;
                    wait_for(Duration::from_secs(15), || {
                        if stopped() {
                            return Ok(true);
                        }
                        match fan.write_mode(self.bus, true) {
                            Ok(()) => {
                                accepted = true;
                                Ok(true)
                            }
                            Err(error) if error.busy() => Ok(false),
                            Err(error) => Err(error),
                        }
                    })?;
                    if stopped() {
                        return Ok(false);
                    }
                    if !accepted {
                        return Err(message(format!(
                            "macOS did not yield control of fan {}",
                            fan.id
                        )));
                    }
                }
                Err(error) => return Err(error),
            }
            if stopped() {
                return Ok(false);
            }
            self.bus.write(target.value)?;
            let verified = wait_for(Duration::from_secs(3), || {
                Ok(stopped() || target.confirmed(self.bus)?)
            })?;
            if stopped() {
                return Ok(false);
            }
            if !verified {
                return Err(message(format!(
                    "fan {} did not confirm the {} RPM target",
                    fan.id,
                    rpm(target.value)?
                )));
            }
        }
        Ok(true)
    }

    pub fn replace(
        &mut self,
        all: &[Fan],
        targets: Vec<Target>,
        mut stopped: impl FnMut() -> bool,
    ) -> Result<Replacement> {
        let previous = self.changed.clone();
        match self.switch_targets(all, targets, &mut stopped) {
            Ok(true) => Ok(Replacement::Applied),
            Ok(false) => Ok(Replacement::Stopped),
            Err(error) if previous.is_empty() => Err(error),
            Err(error) => match self.switch_targets(all, previous, stopped) {
                Ok(true) => Ok(Replacement::KeptPrevious(error)),
                Ok(false) => Ok(Replacement::Stopped),
                Err(rollback) => Err(message(format!(
                    "{error}; the previous fan targets could not be restored: {rollback}"
                ))),
            },
        }
    }

    fn switch_targets(
        &mut self,
        all: &[Fan],
        targets: Vec<Target>,
        stopped: impl FnMut() -> bool,
    ) -> Result<bool> {
        let removed: Vec<_> = self
            .changed
            .iter()
            .filter(|previous| {
                !targets
                    .iter()
                    .any(|target| target.fan.id == previous.fan.id)
            })
            .map(|previous| previous.fan)
            .collect();
        if !self.apply(all, targets, stopped)? {
            return Ok(false);
        }
        automatic(self.bus, &removed, false)?;
        self.changed
            .retain(|target| !removed.iter().any(|fan| fan.id == target.fan.id));
        Ok(true)
    }

    fn unlock(&mut self, all: &[Fan], refused: crate::smc::Error) -> Result<()> {
        if self.enabled_test {
            return Ok(());
        }
        let mut flag = self.bus.optional(TEST)?.ok_or(refused)?;
        if byte(flag)? != 0 {
            return Err(message("Ftst is already active; use fans auto to clear it"));
        }
        for fan in all {
            if !self.changed.iter().any(|changed| changed.fan.id == fan.id)
                && !matches!(fan.mode(self.bus)?, Some(0 | 3))
            {
                return Err(message(format!(
                    "fan {} must be under automatic control before using Ftst",
                    fan.id
                )));
            }
        }
        flag.data[0] = 1;
        self.enabled_test = true;
        self.bus.write(flag)
    }

    pub fn verify(&self) -> Result<()> {
        for target in &self.changed {
            if !target.confirmed(self.bus)? {
                return Err(message(format!(
                    "fan {} lost its manual {} RPM target",
                    target.fan.id,
                    rpm(target.value)?
                )));
            }
        }
        Ok(())
    }

    pub fn reapply(
        &mut self,
        all: &[Fan],
        speed: Speed,
        mut stopped: impl FnMut() -> bool,
    ) -> Result<bool> {
        let controlled: Vec<_> = self.changed.iter().map(|target| target.fan).collect();
        self.finish()?;
        if stopped() {
            return Ok(false);
        }
        let targets = self.prepare(&controlled, speed)?;
        self.apply(all, targets, stopped)
    }

    pub fn release(&mut self, selected: &[Fan], all: bool) -> Result<bool> {
        let was_selected = |target: &Target| selected.iter().any(|fan| fan.id == target.fan.id);
        let stopping = self.changed.iter().all(was_selected);
        automatic(self.bus, selected, stopping && (all || self.enabled_test))?;
        self.changed.retain(|fan| !was_selected(fan));
        if stopping {
            self.enabled_test = false;
        }
        Ok(stopping)
    }

    pub fn finish(&mut self) -> Result<()> {
        let changed: Vec<_> = self.changed.drain(..).map(|target| target.fan).collect();
        let enabled_test = std::mem::take(&mut self.enabled_test);
        automatic(self.bus, &changed, enabled_test)
    }
}

#[cfg(test)]
pub(crate) mod tests;

impl<B: Bus> Drop for Session<'_, B> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
