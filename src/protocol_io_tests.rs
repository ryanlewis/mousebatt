//! Device selection, retries and writes in `protocol`, driven through its two
//! public entry points against the scripted devices in `fake_hid`. Replies are
//! the captures quoted in `protocol`'s own tests unless marked as made up.
use crate::hid::Reaction::{Answer, Fail};
use crate::hid::{sent, FakeDevice, HidDeviceInfo, Reaction, PULSAR_VID, VAXEE_VID};
use crate::protocol::{
    read_battery, set_polling, BatteryStatus, ReadResult, LAST_DEVICE, PULSAR_RATES, VAXEE_RATES,
};
use std::time::{Duration, Instant};

const NO_REQUESTS: [Vec<u8>; 0] = [];

fn device(
    path: &str,
    (vid, pid): (u16, u16),
    (usage_page, usage): (u16, u16),
    product: &str,
) -> HidDeviceInfo {
    HidDeviceInfo {
        path: path.encode_utf16().chain([0]).collect(),
        vid,
        pid,
        usage_page,
        usage,
        product: product.into(),
        input_len: 0,
        output_len: 0,
        feature_len: 0,
    }
}

/// PIDs of the Pulsar and usages of the Pulsar and VAXEE here are made up; the
/// code reads neither.
fn pulsar_info() -> HidDeviceInfo {
    HidDeviceInfo {
        input_len: 17,
        output_len: 17,
        ..device("pulsar", (PULSAR_VID, 1), (0xff02, 2), "8K Dongle Gen.2")
    }
}

/// A second Pulsar device, a mouse on its cable. Name made up.
fn pulsar_cabled_info() -> HidDeviceInfo {
    HidDeviceInfo {
        product: "X3 LHD".into(),
        path: vec![1, 0],
        ..pulsar_info()
    }
}

fn xs1_info(interface: u8) -> HidDeviceInfo {
    let path = format!(r"\\?\HID#VID_3710&PID_5403&MI_{interface:02}#made-up");
    HidDeviceInfo {
        feature_len: 65,
        ..device(&path, (PULSAR_VID, 0x5403), (0xffff, 1), "Pulsar Dongle")
    }
}

fn vaxee_info() -> HidDeviceInfo {
    HidDeviceInfo {
        feature_len: 64,
        ..device("vaxee", (VAXEE_VID, 0x2001), (0xff05, 1), "4K Dongle")
    }
}

/// A second VAXEE device, a mouse on its cable. Name and PID made up.
fn vaxee_cabled_info() -> HidDeviceInfo {
    HidDeviceInfo {
        product: "XE-S".into(),
        path: vec![2, 0],
        pid: 0x1008,
        ..vaxee_info()
    }
}

/// Plug in `devices`, none of which has been read before.
fn plug_in(devices: Vec<FakeDevice>) {
    LAST_DEVICE.set(None);
    crate::hid::plug_in(devices);
}

/// Make `info` the device that gave the last good reading.
fn last_read(info: &HidDeviceInfo) {
    LAST_DEVICE.set(Some(info.path.clone()));
}

/// `set_polling` with `info` as the last device read.
fn set_polling_of(info: &HidDeviceInfo, hz: u16) -> bool {
    last_read(info);
    set_polling(hz)
}

fn answers(reports: Vec<Vec<u8>>) -> Vec<Reaction> {
    reports.into_iter().map(|r| Answer(vec![r])).collect()
}

fn reading() -> BatteryStatus {
    match read_battery() {
        ReadResult::Ok(status) => status,
        ReadResult::NoResponse(name) => panic!("no response from {name}"),
        ReadResult::NoDevice => panic!("no device"),
    }
}

/// Name of the device that was found but didn't answer.
fn silent_device() -> String {
    match read_battery() {
        ReadResult::NoResponse(name) => name,
        ReadResult::Ok(status) => panic!("{} answered", status.product),
        ReadResult::NoDevice => panic!("no device"),
    }
}

/// `(hz, max_hz)` of a reading.
fn rates(status: &BatteryStatus) -> Option<(u16, u16)> {
    status.polling.map(|p| (p.hz, p.max_hz))
}

// ---------------------------------------------------------------------------
// Device selection.

#[test]
fn no_device() {
    plug_in(vec![]);
    assert!(matches!(read_battery(), ReadResult::NoDevice));
    assert!(!set_polling(1000));
}

#[test]
fn near_misses_are_ignored() {
    let cases = [
        // Another vendor on each usage page.
        (0x046d, 0xff02, 1),
        (0x046d, 0xffff, 1),
        (0x046d, 0xff05, 1),
        // Each vendor on a page of the other, or an unknown one.
        (PULSAR_VID, 0xff05, 1),
        (PULSAR_VID, 0x0001, 1),
        (VAXEE_VID, 0xff02, 1),
        (VAXEE_VID, 0xffff, 1),
        // The XS-1 page also needs usage 1.
        (PULSAR_VID, 0xffff, 2),
    ];
    for (vid, page, usage) in cases {
        let info = || HidDeviceInfo {
            output_len: 17,
            feature_len: 65,
            ..device("near miss", (vid, 1), (page, usage), "Other")
        };
        plug_in(vec![FakeDevice::new(info(), vec![])]);
        let case = format!("{vid:04x} {page:04x}:{usage:04x}");
        assert!(matches!(read_battery(), ReadResult::NoDevice), "{case}");
        assert!(!set_polling_of(&info(), 1000), "{case}");
        assert_eq!(sent(0), NO_REQUESTS, "{case}");
    }
}

#[test]
fn read_prefers_pulsar_then_xs1_then_vaxee() {
    let locked = FakeDevice::locked;
    plug_in(vec![
        locked(vaxee_info()),
        locked(xs1_info(3)),
        locked(pulsar_info()),
    ]);
    // A silent device still wins: there is no fall-through to the next vendor.
    assert_eq!(silent_device(), "Pulsar 8K Dongle Gen.2");
    plug_in(vec![locked(vaxee_info()), locked(xs1_info(3))]);
    assert_eq!(silent_device(), "Pulsar Dongle");
    plug_in(vec![locked(vaxee_info())]);
    assert_eq!(silent_device(), "VAXEE 4K Dongle");
}

/// Two devices of each family.
const PAIRS: [fn() -> HidDeviceInfo; 6] = [
    pulsar_info,
    pulsar_cabled_info,
    || xs1_info(3),
    || xs1_info(2),
    vaxee_info,
    vaxee_cabled_info,
];

#[test]
fn set_polling_writes_only_to_the_last_device_read() {
    let plug_in_all = || {
        let failing = |info: fn() -> _| FakeDevice::new(info(), vec![Fail, Fail]);
        plug_in(PAIRS.map(failing).into());
    };
    for (target, info) in PAIRS.into_iter().enumerate() {
        plug_in_all();
        assert!(!set_polling_of(&info(), 1000));
        // Twice, as the first may only wake it, and then no other device.
        let expected: [usize; 6] = std::array::from_fn(|i| if i == target { 2 } else { 0 });
        assert_eq!(std::array::from_fn(|i| sent(i).len()), expected);
    }

    // Nothing read yet, or the device read is gone.
    plug_in_all();
    assert!(!set_polling(1000));
    let unplugged = device("unplugged", (PULSAR_VID, 1), (0xff02, 2), "X3");
    assert!(!set_polling_of(&unplugged, 1000));
    assert_eq!(std::array::from_fn(|i| sent(i).len()), [0; 6]);
}

#[test]
fn set_polling_needs_an_open_device() {
    for info in PAIRS {
        plug_in(vec![FakeDevice::locked(info())]);
        assert!(!set_polling_of(&info(), 1000));
    }
}

// ---------------------------------------------------------------------------
// Pulsar.

/// A 17-byte Pulsar report: leading bytes, zeros, checksum.
fn pulsar(head: &[u8], ck: u8) -> Vec<u8> {
    let mut r = head.to_vec();
    r.resize(16, 0);
    r.push(ck);
    r
}

fn pulsar_power_request() -> Vec<u8> {
    pulsar(&[0x08, 0x04], 0x49)
}

/// Made up: 73 %, not charging, 3912 mV.
fn pulsar_power_reply() -> Vec<u8> {
    pulsar(&[0x08, 0x04, 0, 0, 0, 0, 73, 0, 0x0f, 0x48], 0xa9)
}

fn pulsar_info_request() -> Vec<u8> {
    pulsar(&[0x08, 0x01, 0, 0, 0, 8, 0x11, 0x22, 0x33, 0x44], 0x9a)
}

/// Captured on the cable, so a 1 kHz ceiling.
fn pulsar_info_reply() -> Vec<u8> {
    let head = [
        0x08, 0x01, 0, 0, 0, 8, 0x8a, 0xdf, 0xdd, 0x21, 0x57, 0x68, 0x02,
    ];
    pulsar(&head, 0x1c)
}

fn pulsar_rate_request() -> Vec<u8> {
    pulsar(&[0x08, 0x08, 0, 0, 0, 2], 0x43)
}

/// The start of a captured 10-byte reply, cut to the 2 bytes asked for: 1 kHz.
fn pulsar_rate_reply() -> Vec<u8> {
    pulsar(&[0x08, 0x08, 0, 0, 0, 2, 0x01, 0x54], 0xee)
}

fn plug_in_pulsar(script: Vec<Reaction>) {
    plug_in(vec![FakeDevice::new(pulsar_info(), script)]);
}

#[test]
fn pulsar_reads_battery_and_polling() {
    plug_in_pulsar(answers(vec![
        pulsar_power_reply(),
        pulsar_info_reply(),
        pulsar_rate_reply(),
    ]));
    let status = reading();
    assert_eq!(status.product, "Pulsar 8K Dongle Gen.2");
    assert_eq!((status.percent, status.charging), (73, false));
    assert_eq!(status.voltage_mv, Some(3912));
    assert_eq!(rates(&status), Some((1000, 1000)));
    assert_eq!(status.polling.unwrap().rates, PULSAR_RATES);
    assert_eq!(
        sent(0),
        [
            pulsar_power_request(),
            pulsar_info_request(),
            pulsar_rate_request()
        ]
    );
}

#[test]
fn pulsar_battery_query_is_retried_once() {
    // Asleep: the first query only wakes it.
    plug_in_pulsar(vec![Answer(vec![]), Answer(vec![pulsar_power_reply()])]);
    assert_eq!(reading().percent, 73);
    assert_eq!(
        sent(0)[..2],
        [pulsar_power_request(), pulsar_power_request()]
    );

    plug_in_pulsar(vec![Fail, Answer(vec![pulsar_power_reply()])]);
    assert_eq!(reading().percent, 73);

    for script in [vec![], vec![Fail, Fail]] {
        plug_in_pulsar(script);
        assert_eq!(silent_device(), "Pulsar 8K Dongle Gen.2");
        assert_eq!(sent(0), [pulsar_power_request(), pulsar_power_request()]);
    }
}

/// The replies of one full reading.
fn pulsar_reading() -> Vec<Reaction> {
    answers(vec![
        pulsar_power_reply(),
        pulsar_info_reply(),
        pulsar_rate_reply(),
    ])
}

#[test]
fn pulsar_reads_the_first_device_that_answers() {
    let silent = || FakeDevice::new(pulsar_info(), vec![]);
    let cabled = || FakeDevice::new(pulsar_cabled_info(), pulsar_reading());
    // An idle dongle, listed first.
    for (case, dongle) in [
        ("silent", silent()),
        ("write fails", FakeDevice::new(pulsar_info(), vec![Fail; 2])),
        ("locked", FakeDevice::locked(pulsar_info())),
    ] {
        plug_in(vec![dongle, cabled()]);
        let status = reading();
        assert_eq!(status.product, "Pulsar X3 LHD", "{case}");
        assert_eq!(rates(&status), Some((1000, 1000)), "{case}");
    }

    plug_in(vec![
        silent(),
        FakeDevice::new(pulsar_cabled_info(), vec![]),
    ]);
    assert_eq!(silent_device(), "Pulsar 8K Dongle Gen.2");
    let twice = [pulsar_power_request(), pulsar_power_request()];
    assert_eq!([sent(0), sent(1)], [twice.clone(), twice]);
}

#[test]
fn pulsar_wakes_the_first_device_before_trying_the_next() {
    let asleep = |info| {
        let mut script = pulsar_reading();
        script.insert(0, Answer(vec![]));
        FakeDevice::new(info, script)
    };
    let awake = |info| FakeDevice::new(info, pulsar_reading());

    plug_in(vec![asleep(pulsar_info()), awake(pulsar_cabled_info())]);
    assert_eq!(reading().product, "Pulsar 8K Dongle Gen.2");
    assert_eq!(sent(1), NO_REQUESTS);
}

#[test]
fn pulsar_returns_to_the_first_device_once_it_is_awake() {
    // It sleeps through the second of three readings.
    let mut first = pulsar_reading();
    first.extend([Answer(vec![]), Answer(vec![])]);
    first.extend(pulsar_reading());
    let mut second = pulsar_reading();
    second.extend(pulsar_reading());
    plug_in(vec![
        FakeDevice::new(pulsar_info(), first),
        FakeDevice::new(pulsar_cabled_info(), second),
    ]);
    assert_eq!(reading().product, "Pulsar 8K Dongle Gen.2");
    assert_eq!(reading().product, "Pulsar X3 LHD");
    assert_eq!(reading().product, "Pulsar 8K Dongle Gen.2");
}

#[test]
fn last_device_is_kept_while_listed() {
    let cable = Some(pulsar_cabled_info().path);
    plug_in(vec![FakeDevice::new(
        pulsar_cabled_info(),
        pulsar_reading(),
    )]);
    reading();
    assert_eq!(LAST_DEVICE.take(), cable);

    // Silent but still there.
    last_read(&pulsar_cabled_info());
    silent_device();
    assert_eq!(LAST_DEVICE.take(), cable);

    // Moved to the dongle, asleep.
    crate::hid::plug_in(vec![FakeDevice::locked(pulsar_info())]);
    last_read(&pulsar_cabled_info());
    silent_device();
    assert_eq!(LAST_DEVICE.take(), None);
}

#[test]
fn pulsar_skips_unrelated_input_reports() {
    // Made up: right command under another report ID, another command, too short.
    let mut other_id = pulsar_power_reply();
    other_id[0] = 0x09;
    plug_in_pulsar(vec![Answer(vec![
        other_id,
        pulsar_info_reply(),
        vec![0x08],
        pulsar_power_reply(),
    ])]);
    assert_eq!(reading().percent, 73);
    assert_eq!(
        sent(0)[..2],
        [pulsar_power_request(), pulsar_info_request()]
    );
}

#[test]
fn pulsar_battery_survives_missing_polling() {
    // No link info: the rate isn't asked for.
    plug_in_pulsar(answers(vec![pulsar_power_reply()]));
    let status = reading();
    assert_eq!((status.percent, rates(&status)), (73, None));
    assert_eq!(sent(0), [pulsar_power_request(), pulsar_info_request()]);

    // Link info but no rate.
    plug_in_pulsar(answers(vec![pulsar_power_reply(), pulsar_info_reply()]));
    let status = reading();
    assert_eq!((status.percent, rates(&status)), (73, None));
    assert_eq!(sent(0).len(), 3);
}

/// Captured: set 500 Hz. The mouse acknowledges with the same bytes.
fn pulsar_set_500() -> Vec<u8> {
    pulsar(&[0x08, 0x07, 0, 0, 0, 2, 0x02, 0x53], 0xef)
}

#[test]
fn pulsar_set_polling() {
    plug_in_pulsar(answers(vec![pulsar_set_500()]));
    assert!(set_polling_of(&pulsar_info(), 500));
    assert_eq!(sent(0), [pulsar_set_500()]);
}

#[test]
fn pulsar_set_polling_is_retried_once() {
    // Made up: an acknowledgement for 1 kHz.
    let wrong_ack = pulsar(&[0x08, 0x07, 0, 0, 0, 2, 0x01, 0x54], 0xef);
    let twice = [pulsar_set_500(), pulsar_set_500()];

    plug_in_pulsar(vec![Answer(vec![]), Answer(vec![pulsar_set_500()])]);
    assert!(set_polling_of(&pulsar_info(), 500));
    assert_eq!(sent(0), twice);

    plug_in_pulsar(answers(vec![wrong_ack.clone(), wrong_ack]));
    assert!(!set_polling_of(&pulsar_info(), 500));
    assert_eq!(sent(0), twice);
}

#[test]
fn pulsar_set_polling_never_moves_on_to_another_mouse() {
    // The dongle's mouse is read, then sleeps through the write.
    plug_in(vec![
        FakeDevice::new(pulsar_info(), pulsar_reading()),
        FakeDevice::new(pulsar_cabled_info(), answers(vec![pulsar_set_500()])),
    ]);
    assert_eq!(reading().product, "Pulsar 8K Dongle Gen.2");
    assert!(!set_polling(500));
    assert_eq!(sent(0)[3..], [pulsar_set_500(), pulsar_set_500()]);
    assert_eq!(sent(1), NO_REQUESTS);
}

// ---------------------------------------------------------------------------
// Pulsar XS-1.

/// A 65-byte XS-1 feature buffer: report ID 0, leading bytes, zeros, checksum.
fn xs1(head: &[u8], ck: u16) -> Vec<u8> {
    let mut buf = vec![0];
    buf.extend_from_slice(head);
    buf.resize(63, 0);
    buf.extend_from_slice(&ck.to_le_bytes());
    buf
}

fn xs1_battery_request() -> Vec<u8> {
    xs1(&[0x00, 0x08, 0x81, 0x01], 0x8a)
}

fn xs1_pending() -> Vec<u8> {
    xs1(&[0x02, 0x08, 0x81, 0x01], 0x8a)
}

/// 98 %.
fn xs1_battery_reply() -> Vec<u8> {
    xs1(&[0x01, 0x08, 0x81, 0x01, 0, 0, 0x62], 0xed)
}

/// Made up: a dongle with no mouse reads `ff`.
fn xs1_no_mouse_reply() -> Vec<u8> {
    xs1(&[0x01, 0x08, 0x81, 0x01, 0, 0, 0xff], 0x018a)
}

/// Not charging.
fn xs1_charging_reply() -> Vec<u8> {
    xs1(&[0x01, 0x08, 0x83, 0x01], 0x8d)
}

/// 2 kHz.
fn xs1_rate_reply() -> Vec<u8> {
    xs1(&[0x01, 0x01, 0x89, 0x02, 0, 0, 0, 0x10], 0x9d)
}

fn xs1_answering(interface: u8) -> FakeDevice {
    let script = answers(vec![
        xs1_battery_reply(),
        xs1_charging_reply(),
        xs1_rate_reply(),
    ]);
    FakeDevice::new(xs1_info(interface), script)
}

#[test]
fn xs1_reads_battery_and_polling_from_interface_3() {
    plug_in(vec![xs1_answering(2), xs1_answering(3)]);
    let status = reading();
    assert_eq!(status.product, "Pulsar Dongle");
    assert_eq!((status.percent, status.charging), (98, false));
    assert_eq!(status.voltage_mv, None);
    assert_eq!(rates(&status), Some((2000, 8000)));
    assert_eq!(status.polling.unwrap().rates, PULSAR_RATES);
    assert_eq!(sent(0), NO_REQUESTS);
    assert_eq!(
        sent(1),
        [
            xs1_battery_request(),
            xs1(&[0x00, 0x08, 0x83, 0x01], 0x8c),
            xs1(&[0x00, 0x01, 0x89, 0x02], 0x8c),
        ]
    );
}

#[test]
fn xs1_waits_for_a_pending_answer() {
    plug_in(vec![FakeDevice::new(
        xs1_info(3),
        vec![
            Answer(vec![xs1_pending(), xs1_pending(), xs1_battery_reply()]),
            Answer(vec![xs1_charging_reply()]),
        ],
    )]);
    let status = reading();
    assert_eq!(status.percent, 98);
    // The rate went unanswered, which costs only that part.
    assert_eq!(rates(&status), None);
    // Polled, not resent.
    assert_eq!(sent(0).len(), 3);
}

#[test]
fn xs1_gives_up_on_a_sleeping_mouse() {
    plug_in(vec![FakeDevice::new(
        xs1_info(3),
        answers(vec![xs1_pending()]),
    )]);
    let start = Instant::now();
    assert_eq!(silent_device(), "Pulsar Dongle");
    assert!(start.elapsed() >= Duration::from_millis(1000));
    assert_eq!(sent(0), [xs1_battery_request()]);
}

#[test]
fn xs1_falls_through_to_the_next_candidate() {
    let first = |script| FakeDevice::new(xs1_info(3), script);
    let cases = [
        ("locked", FakeDevice::locked(xs1_info(3))),
        ("battery fails", first(vec![Fail])),
        (
            "charging fails",
            first(vec![Answer(vec![xs1_battery_reply()]), Fail]),
        ),
        (
            "no mouse",
            first(answers(vec![xs1_no_mouse_reply(), xs1_charging_reply()])),
        ),
    ];
    for (case, device) in cases {
        plug_in(vec![device, xs1_answering(2)]);
        assert_eq!(reading().percent, 98, "{case}");
        assert_eq!(sent(1).len(), 3, "{case}");
    }
}

#[test]
fn xs1_dongle_without_a_mouse_is_no_response() {
    plug_in(vec![FakeDevice::new(
        xs1_info(3),
        answers(vec![xs1_no_mouse_reply(), xs1_charging_reply()]),
    )]);
    assert_eq!(silent_device(), "Pulsar Dongle");
}

#[test]
fn xs1_reading_is_named_after_the_device_that_answered() {
    // An idle dongle and a mouse on its cable.
    let cabled = || HidDeviceInfo {
        pid: 0x3408,
        product: "X2A v3".into(), // made up
        ..xs1_info(2)
    };
    let script = answers(vec![xs1_battery_reply(), xs1_charging_reply()]);
    plug_in(vec![
        FakeDevice::locked(xs1_info(3)),
        FakeDevice::new(cabled(), script),
    ]);
    assert_eq!(reading().product, "Pulsar X2A v3");

    // Neither answers: still the first one's name.
    plug_in(vec![
        FakeDevice::locked(xs1_info(3)),
        FakeDevice::locked(cabled()),
    ]);
    assert_eq!(silent_device(), "Pulsar Dongle");
}

/// Captured: set 1 kHz.
fn xs1_set_1000() -> Vec<u8> {
    xs1(&[0x00, 0x01, 0x09, 0x02, 0, 0, 0, 0x08], 0x14)
}

#[test]
fn xs1_set_polling_is_retried_once() {
    let ack = xs1(&[0x01, 0x01, 0x09, 0x02, 0, 0, 0, 0x08], 0x15);
    // Made up: an acknowledgement for 2 kHz.
    let wrong_ack = xs1(&[0x01, 0x01, 0x09, 0x02, 0, 0, 0, 0x10], 0x1d);
    let plug_in_xs1 = |replies| plug_in(vec![FakeDevice::new(xs1_info(3), answers(replies))]);

    plug_in_xs1(vec![ack.clone()]);
    assert!(set_polling_of(&xs1_info(3), 1000));
    assert_eq!(sent(0), [xs1_set_1000()]);

    plug_in_xs1(vec![wrong_ack.clone(), ack]);
    assert!(set_polling_of(&xs1_info(3), 1000));
    assert_eq!(sent(0), [xs1_set_1000(), xs1_set_1000()]);

    plug_in_xs1(vec![wrong_ack.clone(), wrong_ack]);
    assert!(!set_polling_of(&xs1_info(3), 1000));
    assert_eq!(sent(0), [xs1_set_1000(), xs1_set_1000()]);
}

// ---------------------------------------------------------------------------
// VAXEE. Every exchange sleeps 100 ms, so these pack several checks each.

/// A 64-byte VAXEE feature reply.
fn vaxee(head: [u8; 6]) -> Vec<u8> {
    let mut r = head.to_vec();
    r.resize(64, 0);
    r
}

fn vaxee_read_request(cmd: u8) -> Vec<u8> {
    vec![0x0e, 0xa5, cmd, 0x01, 0x01]
}

/// Made up: 17 steps of 5 % = 85 %.
fn vaxee_battery_reply() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0x0b, 0x01, 0x01, 17])
}

/// Made up: charging.
fn vaxee_charging_reply() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0x10, 0x01, 0x01, 1])
}

/// 2 kHz.
fn vaxee_rate_reply() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0x07, 0x01, 0x01, 0x03])
}

/// Made up: a zero command byte marks a buffer the mouse hasn't filled.
fn vaxee_invalid_reply() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0, 0, 0, 0])
}

fn plug_in_vaxee(script: Vec<Reaction>) {
    plug_in(vec![FakeDevice::new(vaxee_info(), script)]);
}

#[test]
fn vaxee_reads_battery_and_polling() {
    plug_in_vaxee(answers(vec![
        vaxee_battery_reply(),
        vaxee_charging_reply(),
        vaxee_rate_reply(),
        vaxee([0x0e, 0xa5, 0x08, 0x01, 0x01, 0x01]),
    ]));
    let status = reading();
    assert_eq!(status.product, "VAXEE 4K Dongle");
    assert_eq!((status.percent, status.charging), (85, true));
    assert_eq!(status.voltage_mv, None);
    assert_eq!(rates(&status), Some((2000, 4000)));
    assert_eq!(status.polling.unwrap().rates, VAXEE_RATES);
    assert_eq!(sent(0), [0x0b, 0x10, 0x07, 0x08].map(vaxee_read_request));
}

#[test]
fn vaxee_retries_after_an_invalid_reply() {
    plug_in_vaxee(answers(vec![
        vaxee_battery_reply(),
        vaxee_invalid_reply(),
        vaxee_battery_reply(),
        vaxee_charging_reply(),
        vaxee_rate_reply(),
        // No tracking mode, so no polling info either.
    ]));
    let status = reading();
    assert_eq!((status.percent, status.charging), (85, true));
    assert_eq!(rates(&status), None);
    // Both halves are asked for again.
    assert_eq!(
        sent(0),
        [0x0b, 0x10, 0x0b, 0x10, 0x07, 0x08].map(vaxee_read_request)
    );
}

#[test]
fn vaxee_gives_up_after_two_attempts() {
    plug_in_vaxee(vec![
        Answer(vec![vaxee_invalid_reply()]),
        Answer(vec![vaxee_charging_reply()]),
        Fail,
        Fail,
    ]);
    assert_eq!(silent_device(), "VAXEE 4K Dongle");
    assert_eq!(sent(0), [0x0b, 0x10, 0x0b, 0x10].map(vaxee_read_request));
}

#[test]
fn vaxee_reads_the_first_device_that_answers() {
    let script = answers(vec![
        vaxee_battery_reply(),
        vaxee_charging_reply(),
        vaxee([0x0e, 0xa5, 0x07, 0x01, 0x01, 0x02]), // made up: 1 kHz
        vaxee([0x0e, 0xa5, 0x08, 0x01, 0x01, 0x01]),
    ]);
    plug_in(vec![
        FakeDevice::new(vaxee_info(), vec![Fail; 4]),
        FakeDevice::new(vaxee_cabled_info(), script),
    ]);
    let status = reading();
    assert_eq!(status.product, "VAXEE XE-S");
    // The ceiling of the cable, not the dongle.
    assert_eq!(rates(&status), Some((1000, 1000)));
    assert_eq!(sent(0), [0x0b, 0x10, 0x0b, 0x10].map(vaxee_read_request));

    plug_in(vec![
        FakeDevice::locked(vaxee_info()),
        FakeDevice::locked(vaxee_cabled_info()),
    ]);
    assert_eq!(silent_device(), "VAXEE 4K Dongle");
}

/// Captured by OpenMouse from an E1 on the same 4K dongle: 35 %.
fn vaxee_e1_battery() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0x0b, 0x01, 0x01, 0x07])
}

/// From the same capture: not charging.
fn vaxee_e1_charging() -> Vec<u8> {
    vaxee([0x0e, 0xa5, 0x10, 0x01, 0x01, 0x00])
}

#[test]
fn vaxee_asks_again_after_a_reply_to_another_command() {
    // Taken at face value, the late charging reply is a battery level of 0 %.
    plug_in_vaxee(answers(vec![
        vaxee_e1_charging(),
        vaxee_e1_charging(),
        vaxee_e1_battery(),
        vaxee_e1_charging(),
    ]));
    let status = reading();
    assert_eq!((status.percent, status.charging), (35, false));
    assert_eq!(
        sent(0)[..4],
        [0x0b, 0x10, 0x0b, 0x10].map(vaxee_read_request)
    );
}

#[test]
fn vaxee_needs_both_replies_to_match() {
    plug_in_vaxee(answers(vec![
        // Only the charging reply matches, then only the battery reply.
        vaxee_e1_charging(),
        vaxee_e1_charging(),
        vaxee_e1_battery(),
        vaxee_e1_battery(),
    ]));
    assert_eq!(silent_device(), "VAXEE 4K Dongle");
}

/// Captured: set 1 kHz.
fn vaxee_set_1000() -> Vec<u8> {
    vec![0x0e, 0xa5, 0x07, 0x02, 0x01, 0x02]
}

#[test]
fn vaxee_set_polling_is_retried_once() {
    // Captured, like the request.
    let ack = vaxee([0x0e, 0xa5, 0x07, 0x03, 0x01, 0x01]);
    let nak = vaxee([0x0e, 0xa5, 0x07, 0x03, 0x01, 0x00]); // made up

    plug_in_vaxee(answers(vec![ack.clone()]));
    assert!(set_polling_of(&vaxee_info(), 1000));
    assert_eq!(sent(0), [vaxee_set_1000()]);

    plug_in_vaxee(answers(vec![nak.clone(), ack]));
    assert!(set_polling_of(&vaxee_info(), 1000));
    assert_eq!(sent(0), [vaxee_set_1000(), vaxee_set_1000()]);

    plug_in_vaxee(answers(vec![nak.clone(), nak]));
    assert!(!set_polling_of(&vaxee_info(), 1000));
    assert_eq!(sent(0), [vaxee_set_1000(), vaxee_set_1000()]);
}

#[test]
fn unsupported_rates_write_nothing() {
    let cases = [
        (pulsar_info(), 3000),
        (xs1_info(3), 3000),
        (vaxee_info(), 125), // a Pulsar rate that VAXEE lacks
    ];
    for (info, hz) in cases {
        let product = info.product.clone();
        last_read(&info);
        crate::hid::plug_in(vec![FakeDevice::new(info, vec![])]);
        assert!(!set_polling(hz), "{product}");
        assert_eq!(sent(0), NO_REQUESTS, "{product}");
    }
}
