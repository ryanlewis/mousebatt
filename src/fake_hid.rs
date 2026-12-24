//! Test stand-in for `hid`: everything in the real module except `enumerate`
//! and `HidDevice`, which here act out a script instead of calling Win32. The
//! script is per thread because tests run in parallel.
use std::cell::RefCell;
use std::collections::VecDeque;

#[path = "hid.rs"]
#[allow(dead_code)] // the Win32 calls are never reached in tests
mod real;
// A glob, so new constants in `hid` need no change here; the definitions below
// shadow the real ones.
pub use real::*;

/// What a device does with one request.
pub enum Reaction {
    /// The transfer itself fails.
    Fail,
    /// The transfer succeeds and these reports become readable, in order.
    Answer(Vec<Vec<u8>>),
}

pub struct FakeDevice {
    info: HidDeviceInfo,
    opens: bool,
    /// One per request; requests past the end succeed but get no answer.
    script: VecDeque<Reaction>,
    readable: VecDeque<Vec<u8>>,
    sent: Vec<Vec<u8>>,
}

impl FakeDevice {
    pub fn new(info: HidDeviceInfo, script: Vec<Reaction>) -> Self {
        FakeDevice {
            info,
            opens: true,
            script: script.into(),
            readable: VecDeque::new(),
            sent: Vec::new(),
        }
    }

    /// A device whose read/write open is refused.
    pub fn locked(info: HidDeviceInfo) -> Self {
        FakeDevice {
            opens: false,
            ..Self::new(info, Vec::new())
        }
    }
}

thread_local! {
    static DEVICES: RefCell<Vec<FakeDevice>> = const { RefCell::new(Vec::new()) };
}

/// Replace this thread's devices; `enumerate` lists them in this order.
pub fn plug_in(devices: Vec<FakeDevice>) {
    DEVICES.set(devices);
}

/// Every request made to the device at `index`, failed transfers included.
pub fn sent(index: usize) -> Vec<Vec<u8>> {
    DEVICES.with_borrow(|devices| devices[index].sent.clone())
}

pub fn enumerate() -> Vec<HidDeviceInfo> {
    DEVICES.with_borrow(|devices| {
        devices
            .iter()
            .map(|d| HidDeviceInfo {
                path: d.info.path.clone(),
                product: d.info.product.clone(),
                ..d.info
            })
            .collect()
    })
}

pub struct HidDevice {
    index: usize,
}

impl HidDevice {
    pub fn open(info: &HidDeviceInfo) -> Option<HidDevice> {
        DEVICES.with_borrow(|devices| {
            let index = devices.iter().position(|d| d.info.path == info.path)?;
            devices[index].opens.then_some(HidDevice { index })
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut FakeDevice) -> R) -> R {
        DEVICES.with_borrow_mut(|devices| f(&mut devices[self.index]))
    }

    /// Input reports queue up, so a late one is still there after the next write.
    pub fn write(&self, data: &[u8]) -> bool {
        self.with(|d| d.info.output_len > 0 && d.request(data))
    }

    /// An empty queue is a timeout, reported at once rather than waited for.
    pub fn read_timeout(&self, _timeout_ms: u32) -> Option<Vec<u8>> {
        self.with(|d| d.readable.pop_front())
    }

    /// The feature buffer holds one report, so a request discards the old one.
    pub fn set_feature(&self, data: &[u8]) -> bool {
        self.with(|d| {
            d.readable.clear();
            d.info.feature_len > 0 && d.request(data)
        })
    }

    /// Steps through the scripted reports, then keeps returning the last.
    pub fn get_feature(&self, report_id: u8) -> Option<Vec<u8>> {
        self.with(|d| {
            let report = if d.readable.len() > 1 {
                d.readable.pop_front()
            } else {
                d.readable.front().cloned()
            };
            report.filter(|r| r.first() == Some(&report_id))
        })
    }
}

impl FakeDevice {
    fn request(&mut self, data: &[u8]) -> bool {
        self.sent.push(data.to_vec());
        match self.script.pop_front() {
            Some(Reaction::Fail) => return false,
            Some(Reaction::Answer(reports)) => self.readable.extend(reports),
            None => {}
        }
        true
    }
}
