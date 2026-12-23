# USB wire protocol

Version **1.0**. This is the protocol on SP1der's vendor-bulk capture interface: the commands the host sends the analyzer, and the replies and capture stream the analyzer sends back.

- Implementation: `crates/sp1der-proto` (`no_std`, no allocation). Per [AGENTS.md](../AGENTS.md) hard rule 2, it is the only definition of these bytes. Firmware and host both use it.
- Users: the firmware (`crates/sp1der-fw/src/usb.rs`) and the host's USB backend (`crates/sp1der/src/usb`), which follows the host rules below: the open sequence, broken-stream detection, and bounded waits.
- Capture records are the same bytes as in [`.sp1cap` files](sp1cap-format.md#records), so a host can write received records straight into a file.
- CMSIS-DAP and the CDC UART bridge are standard classes on other interfaces of the same USB device. This document covers only how the capture interface is told apart from them ([USB interfaces](#usb-interfaces)).

## Conventions

- All integers are little-endian.
- Capture timestamps are nanoseconds (u64) since the trigger. Device clock times are nanoseconds (u64) since the device powered on. See [Timebase](#timebase).
- Strings are UTF-8, not NUL-terminated.
- "Host" is the PC (CLI, MCP server, browser). "Device" is the analyzer firmware.

## USB interfaces

The analyzer is one composite USB device with three functions:

| Function | Class / subclass / protocol | Defined by |
| --- | --- | --- |
| Capture (this protocol) | `FF` / `53` / `01`, interface string `SP1der capture` | `sp1der_proto::usb` |
| DUT debug probe | CMSIS-DAP v2: `FF` / `00` / `00`, interface string containing `CMSIS-DAP` | [CMSIS-DAP](https://arm-software.github.io/CMSIS-DAP/latest/) |
| DUT UART bridge | CDC ACM | USB CDC |

- CMSIS-DAP v2 is also a vendor-specific (`FF`) interface. Hosts find the capture interface by the full class, subclass and protocol triple (`usb::is_capture_interface`), never by interface number or by class alone. Its interface string never contains `CMSIS-DAP`, so probe-rs never mistakes it for a probe.
- The protocol byte `01` identifies the framing below, not the protocol version. The version travels in every frame.
- The capture interface is meant to be claimed through WebUSB as well as natively, so the firmware will add WebUSB and Microsoft OS 2.0 descriptors (Windows then binds WinUSB with no driver install). Those descriptors are not defined yet; they will be added to `sp1der_proto::usb` with the firmware (M1).
- The USB vendor and product IDs (`VENDOR_ID`, `PRODUCT_ID`), manufacturer and product strings are in `sp1der_proto::usb`. The IDs are provisional: `1209`:`0001` is a [pid.codes](https://pid.codes) test ID, for development only, to be replaced by an allocated product ID before boards are distributed. Hosts may use them to list candidate devices, but still find the capture interface by its class triple.

## Transport

The capture interface has one bulk OUT endpoint (host to device) and one bulk IN endpoint (device to host); at USB full speed their packets are 64 bytes. Each is treated as a byte stream. A message may span several USB transfers, and one transfer may hold several messages, so receivers must not assume transfer boundaries mean anything.

## Framing

Each message travels as one frame:

```text
on the wire:  COBS(decoded frame) 00
decoded:      major u8 | msg_type u8 | seq u16 | payload | crc32 u32
```

| Offset (decoded) | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | major | Sender's protocol major version. |
| 1 | 1 | msg_type | `0x01..=0x7F` host to device, `0x80..=0xFF` device to host. |
| 2 | 2 | seq | Frame counter, per direction, starting anywhere and wrapping at 65,536. |
| 4 | n | payload | Depends on `msg_type`. At most 2,040 bytes. |
| 4 + n | 4 | crc32 | CRC-32/ISO-HDLC (the zlib CRC) of bytes `0 .. 4 + n`. |

- **COBS** ([Cheshire and Baker, 1999](https://doi.org/10.1109/90.769765)) removes every `0x00` byte, at a cost of 1 byte per 254 plus 1. A `0x00` then ends each frame.
- **Sizes.** A decoded frame is 8 to 2,048 bytes (`MAX_MESSAGE_LEN`). On the wire that is at most 2,058 bytes with the delimiter (`MAX_FRAME_LEN`). Receivers drop longer frames.
- **Empty frames** (two delimiters in a row) are ignored. A sender may write a lone `0x00` at any time; the host writes one when it opens the device, so the device's decoder starts clean.

### Example

`Abort` with `seq` 1:

```text
decoded: 01 03 01 00 61 37 a5 82        major 1, type 0x03, seq 1, no payload, CRC
wire:    04 01 03 01 05 61 37 a5 82 00
```

### Resynchronization

A receiver can join the stream at any byte, and can survive corrupt bytes:

1. Bytes accumulate until a `0x00`. Each `0x00` ends a frame, valid or not.
2. A frame is rejected if it overflows the receive buffer, ends inside a COBS block, is shorter than 8 bytes, or fails the CRC. The receiver counts the error and starts the next frame after the `0x00`.
3. The first frame after joining mid-stream is normally a fragment and fails the CRC. Everything after the next `0x00` decodes normally.

USB bulk transfers already carry their own CRC and retries, so corruption in transit is not expected. The CRC is there for the mid-stream join, and for bugs.

A device that gives up on a frame part way (its write timed out) writes a lone `0x00` before its next frame, so the cut frame fails on its own and the next one decodes. The host sees the cut frame's `seq` gap. A send (one message, or one record with all its parts) that is not done within 250 ms is cut off this way. The device then treats the link as stalled: it drops all capture data at once until a probe (a lone `0x00`, tried every 10 ms) gets through. Each dropped message or record, even one of several parts, uses one `seq`, so the gap shows but is smaller than the number of frames lost. Replies to commands, `Armed`, `Triggered` and `Finished` are still tried for up to 250 ms each. So after a host stops reading for longer than a send's 250 ms, it loses all capture data until it reads again, and sees the gap when it does.

### Detecting a broken stream

The host must never treat a damaged stream as complete. It has these checks, in `sp1der-proto` unless noted:

| Failure | How the host sees it |
| --- | --- |
| Corrupt or partial frame | `FrameDecoder` returns a `FrameError` (too long, broken COBS, too short, CRC mismatch). |
| Lost frame | `SeqTracker::observe` returns `Missed(n)`: a gap of 1 to 32,768 frames. |
| Duplicate, reordered or restarted frame | `SeqTracker::observe` returns `Behind(n)`: the `seq` is up to 32,767 behind the expected one. |
| Frame with a good CRC that doesn't decode | `DeviceMessage::from_frame` returns a `DecodeError`. |
| Record parts lost, interleaved or oversized | `RecordAssembler::push` returns an `AssemblyError`. |
| Capture data the device could not buffer | [Overflow records](#kind-0x02-overflow), and the `lost` and `overflows` counts in `Status` and `Finished`. |
| Device unplugged, reset or hung | USB transfer errors, a reply that misses the host's timeout, or `Finished` never arriving (host code). |

Rules for the host:

- Every failure in the table except device overflow (which the device already reports) is **damage**. A frame error is lost data, because the bad bytes may have been a whole message.
- On any damage, call `RecordAssembler::reset` (the record in progress is lost), and, during a capture, write an overflow record into the capture at that point and report it. Its lost count is 0 (unknown). Its timestamp is the timestamp of the last record received, or 0 if none was. The host never drops damage silently.
- The parts of one record travel in consecutive frames. `RecordAssembler::push` takes each part's frame `seq` and refuses a part that doesn't directly follow the previous one, so the head of one record and the tail of another are never spliced together, even when their offsets fit.
- A part may not claim a body over `MAX_RECORD_BODY` (1 MiB), so a host can size its reassembly buffer from the first part safely.

**Opening the device.** The device may still be streaming from an earlier session. The host:

1. sends a lone `0x00`, calls `FrameDecoder::reset`, `SeqTracker::reset` and `RecordAssembler::reset`;
2. sends `GetInfo` and drops every message until the `DeviceInfo` whose `to_seq` matches;
3. sends `GetStatus`; if the state isn't idle, sends `Abort` and drops messages until `Finished`.

A device restart also resets the device's `seq`; the host sees `Behind` or a large `Missed` and opens the device again.

**Lost commands.** A command whose frame is lost or damaged on the way to the device gets no reply. The host times out (hard rule 6). It may resend an idempotent command (`GetInfo`, `GetStatus`, `SetPower`, `Abort`) with a new `seq`. Before resending `Arm` or `SelfTest`, it sends `GetStatus` first: if the device is already armed, the first command arrived and only the reply was lost. Replies are matched by `to_seq`, so a late reply to an earlier command is never taken for the reply to a newer one.

**Liveness.** The stream can be quiet for a long time while a capture waits for its trigger. The host bounds every wait by the arm's trigger timeout plus its max duration plus a margin, and may poll with `GetStatus` (which always gets a reply) to check the device is alive. A wait never hangs (hard rule 6).

## Versioning

The protocol version is `major.minor`, currently **1.0** (`PROTOCOL_MAJOR`, `PROTOCOL_MINOR`).

- **Minor** bump: new message types, record kinds, error codes, refusal reasons, device states, finish reasons, capability and flag bits, argument field ids, or fields appended to the end of a message payload. Receivers skip unknown device message types and unknown record kinds, keep unknown values of those open sets, and ignore trailing payload bytes after the fields they know.
- **Closed sets**, which never grow within a major version: edge direction (falling, rising), the boolean fields (power enabled, error flags bit 0), and the enum values in commands (capture mode, trigger kind, pattern direction, INT edge, DUT safety). A device answers an unknown command value with `Malformed`. `Armed` reports only a mode the host asked for, so a host never sees a mode it doesn't know.
- **Record bodies** have exact lengths and never grow. A record that needs another field is a new kind.
- **Major** bump: anything else.
- **Version-stable parts**, the same in every major version:
  - the frame layout above, so any host can read the major version in any frame header;
  - `GetInfo` (`0x01`) and its payload;
  - the first four fields of `DeviceInfo` (`0x82`): `to_seq`, major, minor, firmware version.

Across major versions, nothing else can be read: not other payloads, and not record bodies. The `Error` `IncompatibleVersion` a device sends is in its own major version; its frame header already says which.

### Negotiation

1. The host sends `GetInfo` with its own version.
2. The device answers `GetInfo` with `DeviceInfo`, whatever the frame's major version.
3. The host checks the device's major. If it differs from its own, the host stops and reports both versions and the firmware version, for example "firmware 0.3.0 speaks protocol 2.0; this sp1der speaks 1.x". It can read these even when it cannot parse the rest of `DeviceInfo`.
4. Minor differences are fine. A host can check the device's minor version before using a command that a newer minor added.

The device refuses every other command whose frame has a different major, with error `IncompatibleVersion`. The host refuses every device frame with a different major, except that it reads the version-stable prefix of `DeviceInfo` (`VersionInfo::decode`) to report it.

## Requests and replies

Every command that reaches the device gets exactly one reply, which quotes the command's frame `seq` in its `to_seq` field (in `Error`, when flags bit 0 is set):

| Command | Success reply | Failure reply |
| --- | --- | --- |
| `GetInfo` | `DeviceInfo` | `Error` |
| `Arm` | `Armed` | `Error` |
| `Abort` | `Ack` | `Error` (`NotActive` if nothing runs) |
| `SelfTest` | `Armed` | `Error` (including `SelfTestRefused`) |
| `SetPower` | `Ack` | `Error` (`Unsupported` without a power monitor) |
| `GetStatus` | `Status` | `Error` |

A command with an unknown type gets `Error` `UnknownMessage`. One that fails to decode gets `Error` `Malformed`. Replies and stream messages share the IN endpoint, in the order the device produced them. The host should apply its own timeout to every reply (hard rule 6).

## Timebase

Two clocks appear in the stream:

- **Device clock:** nanoseconds since the device powered on (u64, monotonic). `Armed`, `Triggered` and `Status` report it.
- **Capture time:** nanoseconds since the trigger. The trigger is time 0 of the capture.

Rules:

1. Every record sent between `Triggered` and `Finished` carries capture time. A host can write these records into a `.sp1cap` file unchanged: the file's "capture start" is the trigger.
2. What time 0 is, per trigger: arming (immediate); the chip select falling edge (CS falling); the start of the matching transaction, which is the first one recorded (byte pattern); the INT edge (INT edge).
3. Protocol captures record nothing before the trigger, so their timestamps are never negative. Raw captures keep pre-trigger samples; [raw records](#kind-0x05-raw) number samples relative to the trigger sample instead of timestamping them.
4. Power records say which clock they use: a reading taken outside a capture (before the trigger, or after `Finished`) has the [`DEVICE_CLOCK` flag](#kind-0x04-power) set and carries device clock time. A reading inside a capture carries capture time. The flag, not the record's position in the stream, decides, so a host that joined mid-stream or lost `Triggered` still reads it correctly.
5. In protocol mode, a transaction already in progress when the trigger fires (its chip select fell, or its first clock edge came, before the trigger) is dropped. It is not recorded and not counted as lost. This can only happen with the immediate and INT edge triggers: CS falling and byte pattern triggers fire at the start of a transaction.

**Trigger time.** `Triggered` gives the trigger instant on the device clock. `Triggered` minus `Armed` is how long the trigger took. To get the trigger's wall-clock time (the `.sp1cap` start time field), the host maps the device clock to its own clock with `GetStatus`: it notes its wall clock when it sends the command (t0) and when the `Status` with the matching `to_seq` arrives (t1), and takes the reply's device time as having been read at (t0 + t1) / 2. The error is at most half the round trip, about 1 ms at full speed. The host repeats this as often as it needs; the device clock does not reset while the device stays powered.

## Host-to-device messages

| Type | Name | Payload |
| --- | --- | --- |
| `0x01` | GetInfo | 2 bytes |
| `0x02` | Arm | variable |
| `0x03` | Abort | empty |
| `0x04` | SelfTest | 13 bytes |
| `0x05` | SetPower | 5 bytes |
| `0x06` | GetStatus | empty |

### `0x01` GetInfo

Version-stable.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | host protocol major |
| 1 | 1 | host protocol minor |

### `0x02` Arm

Arms a capture. The device replies `Armed`, sends `Triggered` when the trigger fires, then the records, then `Finished`. If the trigger never fires, `Finished` (reason trigger timeout) follows `Armed` directly.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | mode | 0 protocol, 1 raw timing. |
| 1 | 4 | trigger timeout (ms) | At least 1: every arm has a timeout. When it expires before the trigger, the capture finishes with reason `TriggerTimeout`. |
| 5 | 4 | max duration (ms) | Recording stops this long after the trigger, with reason `Duration`. At least 1 in protocol mode, so every protocol capture ends. 0 (no time limit) is allowed only in raw mode, which ends after its samples. |
| 9 | 1 | trigger kind | See below. |
| 10 | t | trigger parameters | Size depends on the kind. |
| 10 + t | m | mode parameters | Size depends on the mode. |

**Triggers:**

| Kind | Name | Parameters | Fires on |
| --- | --- | --- | --- |
| 0 | Immediate | none | Arming. |
| 1 | CS falling | `cs` u8 | A chip select falling edge. `cs` is the EXI device number, or `0xFF` for any. |
| 2 | Byte pattern | see below | The first transaction containing the pattern. Protocol mode only. That transaction is the first one recorded. |
| 3 | INT edge | `edge` u8 | An edge on the device interrupt line: 0 falling, 1 rising, 2 either. |

**Byte pattern parameters** (5 + 2 × `len` bytes):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | cs | Chip select, or `0xFF` for any. |
| 1 | 1 | direction | 0 DO (console to device), 1 DI (device to console). |
| 2 | 2 | within | Search window: the pattern must end within the first `within` bytes. |
| 4 | 1 | len | Pattern length, 1 to 8. Any value decodes (`len` value and mask bytes follow); a value outside 1 to 8 is then refused as field 3. |
| 5 | len | value | |
| 5 + len | len | mask | Byte `i` matches data byte `d` when `d & mask[i] == value[i] & mask[i]`. |

**Protocol mode parameters** (12 bytes). 0 means no limit. The capture finishes with reason `Limit` when any limit is reached. The required max duration above still applies, so a capture with none of these limits still ends.

A transaction already in progress when the trigger fires is dropped, not recorded and not counted as lost ([Timebase](#timebase), rule 5).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | max transactions |
| 4 | 4 | max payload bytes (DO plus DI) |
| 8 | 4 | max bytes stored per direction of one transaction. The rest is dropped and the transaction gets the truncated flag. |

**Raw timing parameters** (13 bytes):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 4 | sample rate (Hz) | The device may round down to a rate it can produce. Raw records carry the actual rate. |
| 4 | 4 | samples | Total, pre-trigger samples included. |
| 8 | 4 | pre-trigger samples | At most `samples`. Must be 0 with the immediate trigger, which has no "before". |
| 12 | 1 | channel mask | Bit `n` samples signal `n` (see [Signals](#signals)). Not 0. |

**Validation.** The device replies `InvalidArgument` with one of these field ids. `ArmConfig::validate` checks the ones that don't depend on the device.

| Id | Field | Invalid when |
| --- | --- | --- |
| 1 | trigger timeout | 0 |
| 2 | trigger | A byte pattern in raw mode, or a trigger whose [capability bit](#0x82-deviceinfo) the device lacks |
| 3 | pattern | `len` not 1 to 8, or `len > within` |
| 4 | sample rate | 0, or above the device's maximum |
| 5 | samples | 0, or more than the buffer holds |
| 6 | pre-trigger | More than `samples`, or not 0 with the immediate trigger |
| 7 | channels | Mask 0 |
| 8 | clock | Self-test clock 0 or unsupported |
| 9 | power period | Power sampling period unsupported |
| 10 | transactions | Self-test transaction count 0 |
| 11 | max duration | 0 in protocol mode |

A value outside a closed set (an unknown mode, trigger kind, pattern direction or INT edge) makes the rest of the payload unparseable, so the device replies `Malformed`, not `InvalidArgument`.

If a capture or self-test is already running, the device replies `Busy`.

### `0x03` Abort

Empty payload. Stops the running capture or self-test. The device replies `Ack`, sends any records still buffered, then `Finished` with reason `Aborted`.

### `0x04` SelfTest

Runs the loopback self-test: spare PIO state machines generate EXI traffic on the capture inputs, through the self-test jumpers, and the device captures it.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 4 | clock (Hz) | Generator clock. |
| 4 | 4 | transactions | How many to generate. At least 1. |
| 8 | 4 | seed | Seed of the generated traffic, so the host can predict it. |
| 12 | 1 | DUT safety | 0 no DUT fitted, 1 hold the DUT in reset. |

**Safety precondition** ([AGENTS.md](../AGENTS.md) hard rule 1). Before it enables any generator output, the device:

1. Watches CLK for EXI clock activity for at least 100 ms (`SELF_TEST_WATCH_MS`; the firmware documents its actual window). If it sees any, the board may be in a running console: it refuses with reason `ClockActivity`.
2. Where the board can sense SP1's 3.3 V supply, checks it. If it is powered, the board is in a console that is on: it refuses with reason `ConsolePowered`.
3. Checks the DUT, according to the DUT safety field:
   - **0, no DUT fitted:** if it reads the DUT supply as powered, a DUT may be fitted and running: it refuses with reason `DutNotInReset`.
   - **1, hold in reset:** it asserts the DUT's RESET line for the whole test. If it can't drive RESET, it refuses with reason `DutResetUnavailable`.

A refusal is an `Error` with code `SelfTestRefused`, the reason, and a detail value. The generator never starts, and no line is driven.

Limits of these checks:

- A console that is on but idle drives no clock, so the clock check alone can't prove the board is out of a console.
- The clock check stops once the generator runs, because the generator then drives CLK itself. A console powered on during the test is not detected by it.
- Until the board senses SP1's 3.3 V (a hardware TODO for the board design, M3, which then sets `ConsolePowered`), the host must also get the operator to confirm the board is not in a console before every self-test, as an explicit operator action (hard rule 6).

If the checks pass, the device arms a protocol capture with an immediate trigger, replies `Armed`, runs the generator, streams the captured records, and finishes with reason `SelfTestDone`. The host compares the records with the traffic it expects from the seed. The traffic pattern is defined in `sp1der_capture::pattern`, shared by firmware and host. It is provisional until M1.

### `0x05` SetPower

Starts or stops DUT power sampling. Samples arrive as [power records](#kind-0x04-power), with or without a capture running.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | enabled | 0 or 1. |
| 1 | 4 | period (µs) | Sampling period. 0 selects the device default. The monitor runs at about 1 to 2 kHz. |

### `0x06` GetStatus

Empty payload. The device replies `Status`.

## Device-to-host messages

| Type | Name | Payload |
| --- | --- | --- |
| `0x80` | Ack | 2 bytes |
| `0x81` | Error | 9 bytes |
| `0x82` | DeviceInfo | 26 + firmware + serial + hardware + 2 × pins bytes |
| `0x83` | Status | 28 bytes |
| `0x84` | Armed | 11 bytes |
| `0x85` | Triggered | 8 bytes |
| `0x86` | Finished | 21 bytes |
| `0x90` | Record | 5 + body bytes |
| `0x91` | RecordPart | 9 + chunk bytes |

Hosts skip message types they don't know.

### `0x80` Ack

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | to_seq |

### `0x81` Error

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 2 | to_seq | The command this answers. Only meaningful when flags bit 0 is set. |
| 2 | 1 | flags | Bit 0: this answers a command. Clear for an error not caused by one. |
| 3 | 1 | code | See below. |
| 4 | 1 | reason | Code-specific. |
| 5 | 4 | arg | Code-specific. |

| Code | Name | reason | arg |
| --- | --- | --- | --- |
| 1 | UnknownMessage | the message type | 0 |
| 2 | Malformed | 0 | 0 |
| 3 | InvalidArgument | field id (see [Arm](#0x02-arm)) | 0 |
| 4 | Busy | current [device state](#0x83-status) | 0 |
| 5 | NotActive | 0 | 0 |
| 6 | IncompatibleVersion | the device's major | 0 |
| 7 | SelfTestRefused | refusal reason (below) | detail |
| 8 | Unsupported | the message type | 0 |
| 9 | Internal | 0 | firmware-specific code |

Hosts keep unknown codes with their reason and argument.

**Self-test refusal reasons:**

| Reason | Name | Detail |
| --- | --- | --- |
| 1 | ClockActivity | Clock edges counted during the check. |
| 2 | DutNotInReset | DUT supply voltage in mV. |
| 3 | DutResetUnavailable | 0 |
| 4 | ConsolePowered | SP1 3.3 V in mV. Reserved until the board can sense it. |

### `0x82` DeviceInfo

The first four fields are version-stable. Strings are UTF-8 with a 1-byte length, so each is at most 255 bytes.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 2 | to_seq | The `GetInfo` this answers. |
| 2 | 1 | protocol major | |
| 3 | 1 | protocol minor | |
| 4 | 1 | firmware length `f` | |
| 5 | f | firmware version | Same encoding as the `.sp1cap` firmware field. |
| 5 + f | 1 | serial length `s` | |
| 6 + f | s | serial number | The same string as the USB serial number descriptor (for example the RP2350 unique ID in hex). Tells several analyzers apart. May be empty. |
| 6 + f + s | 1 | hardware length `h` | |
| 7 + f + s | h | hardware | What the firmware runs on: a board name and revision such as `sp1der-v1.0`, or `pico2` for a bare Pico 2 bench setup. May be empty. |
| 7 + f + s + h | 4 | system clock (Hz) | |
| 11 + f + s + h | 4 | capture buffer (bytes) | |
| 15 + f + s + h | 2 | max message length | Largest decoded frame the device sends and accepts. |
| 17 + f + s + h | 4 | capabilities | See below. |
| 21 + f + s + h | 4 | max raw sample rate (Hz) | 0 without raw timing. |
| 25 + f + s + h | 1 | pin count `p` | |
| 26 + f + s + h | 2p | pin map | `(signal, gpio)` pairs, same encoding as the `.sp1cap` pin map field. |

**Capability bits** (`capability` module; `DeviceInfo::has` tests them). The immediate trigger needs no bit: every device supports it. Hosts ignore bits they don't know.

| Bit | Name | Meaning |
| --- | --- | --- |
| 0 | PROTOCOL_CAPTURE | Protocol-mode capture. |
| 1 | RAW_TIMING | Raw timing capture. |
| 2 | SELF_TEST | Loopback self-test generator. |
| 3 | POWER_MONITOR | DUT power monitor (`SetPower`). |
| 4 | DUT_RESET | Can hold the DUT in reset (self-test DUT safety 1). |
| 5 | TRIGGER_CS_FALLING | CS falling trigger. |
| 6 | TRIGGER_PATTERN | Byte pattern trigger. |
| 7 | TRIGGER_INT_EDGE | INT edge trigger. |

### `0x83` Status

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 2 | to_seq | The `GetStatus` this answers. |
| 2 | 1 | state | 0 idle, 1 armed (waiting for trigger), 2 capturing, 3 self-test. Hosts keep unknown values. |
| 3 | 1 | power sampling | 0 off, 1 on. |
| 4 | 8 | device time (ns) | Current [device clock](#timebase). |
| 12 | 4 | buffer used (bytes) | Captured data waiting to be sent. |
| 16 | 4 | transactions | Recorded since the last arm. |
| 20 | 4 | lost | Transactions lost to overflow since the last arm, where the device knew the count. |
| 24 | 4 | overflows | Losses since the last arm: overflow records sent, plus messages and records the device failed to send whole (one each, however many frames). |

A capture that has ended shows state idle; its outcome is in the `Finished` message.

### `0x84` Armed

A capture or self-test is armed and waits for its trigger.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | to_seq (the Arm or SelfTest command) |
| 2 | 1 | mode: 0 protocol, 1 raw timing |
| 3 | 8 | device time when armed (ns) |

### `0x85` Triggered

The trigger fired. This instant is time 0 of the capture.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | device time when the trigger fired (ns) |

### `0x86` Finished

The capture ended. Every record of the capture was sent before this message.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | reason | 0 limit reached (or all raw samples taken), 1 trigger timeout, 2 max duration, 3 aborted, 4 self-test done, 5 device error (an `Error` precedes it). Hosts keep unknown values. |
| 1 | 4 | transactions | Recorded. |
| 5 | 8 | bytes | Payload bytes recorded (DO plus DI, or raw samples). |
| 13 | 4 | lost | Transactions lost to overflow, where the device knew the count. Nothing was lost only when `overflows` is also 0. |
| 17 | 4 | overflows | Losses: overflow records sent, plus messages and records the device failed to send whole (one each, however many frames). One loss can count twice (an overflow record that was itself dropped). |

### `0x90` Record

One whole capture record: a 5-byte [record prefix](sp1cap-format.md#records) (kind u8, body length u32), then the body. The body length must equal the rest of the payload. Bodies of up to 2,035 bytes fit (`MAX_RECORD_BODY_IN_MESSAGE`).

### `0x91` RecordPart

One piece of a record too large for one message.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 5 | record prefix | Kind and **full** body length; the same in every part. |
| 5 | 4 | offset | Where this chunk goes in the body. |
| 9 | n | chunk | 1 to 2,031 bytes (`MAX_PART_CHUNK`). `offset + n` must not exceed the body length. |

Rules:

- The parts of one record are sent in order, back to back, in frames with consecutive `seq`. No other message is sent between them.
- The first part has offset 0. The last ends at the body length.
- A record that fits in one `Record` message is never split.
- The body length is at most `MAX_RECORD_BODY` (1,048,576 bytes). The device truncates transactions (with the truncated flag) and splits raw sample blocks into several raw records to stay under it. Hosts refuse a part that claims more.

A host that sees a part that doesn't continue the record in progress (wrong record, wrong offset, or not the next `seq`), or another message in the middle of a record, drops the partial record and reports it as lost. `RecordAssembler` in `sp1der-proto` checks these rules.

The device sends records with `send_record_frames`, which encodes each frame, parts included, straight into one `MAX_FRAME_LEN` buffer (`encode_frame_in_place`), so a send needs no other buffer. `RecordFrames` produces the same frames one call at a time, for a sender that must wait between frames (the firmware's async USB writes). Both refuse a record over `MAX_RECORD_BODY`. `send_record` and `encode_frame` do the same with temporary stack buffers, for hosts and tests.

## Capture records

The stream carries the `.sp1cap` record kinds. Kinds `0x01` and `0x02` are specified in [sp1cap-format.md](sp1cap-format.md#records). This protocol adds three more. `.sp1cap` 1.1 also specifies kind `0x03` (edge). `.sp1cap` readers keep kinds they don't know (1.0 readers: `0x03` to `0x05`) as unknown records, so they round-trip through files unchanged.

| Kind | Name | Body |
| --- | --- | --- |
| `0x01` | transaction | [sp1cap-format.md](sp1cap-format.md#kind-0x01-transaction) |
| `0x02` | overflow | [sp1cap-format.md](sp1cap-format.md#kind-0x02-overflow) |
| `0x03` | edge | 10 bytes |
| `0x04` | power | 15 bytes |
| `0x05` | raw | 13 + samples bytes |

Hosts skip kinds they don't know. Each body has an exact length that never changes; a record that needs another field becomes a new kind.

### Kind `0x02` overflow

The device's buffer filled and capture data was lost at this point. Overflow is always reported, never silent: the device sends one overflow record per gap, with the number of transactions lost when it knows it (0 when it doesn't). The device keeps its own ring buffer from silently overwriting data that was not sent yet. See [sp1cap-format.md](sp1cap-format.md#kind-0x02-overflow) for the layout.

### Kind `0x03` edge

A timestamped edge on one signal. The firmware emits these for chip select edges, so each CS-low window has exact start and end times, and for INT edges.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | timestamp (ns since the trigger) |
| 8 | 1 | signal (see [Signals](#signals)) |
| 9 | 1 | edge: 0 falling, 1 rising |

### Kind `0x04` power

One DUT power monitor reading. The monitor averages over its conversion time, so short peaks read low: treat values as lower bounds on peak current.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 8 | timestamp (ns) | When the reading completed: capture time inside a capture, device clock outside one (flags bit 1 set; see [Timebase](#timebase)). |
| 8 | 4 | current (µA) | i32. Negative means current flowing back into the supply. |
| 12 | 2 | bus voltage (mV) | |
| 14 | 1 | flags | Bit 0: overrange (the true current is at least this). Bit 1: device clock (the timestamp is device clock time, because the reading was taken outside a capture). Other bits reserved and preserved. |

### Kind `0x05` raw

A block of raw timing samples. A raw capture is usually larger than one message, so it is sent as record parts, possibly as several raw records.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 8 | first sample | i64. Number of the first sample in this block, counted from the trigger sample (number 0). Negative for pre-trigger samples. |
| 8 | 4 | sample rate (Hz) | Actual rate; not 0. |
| 12 | 1 | channel mask | Signals that were sampled. |
| 13 | n | samples | One byte per sample. Bit `k` is the level of signal `k`. Bits outside the mask read 0. |

Sample `i` of the block is number `first + i`, taken `(first + i) × 10⁹ / rate` ns after the trigger (before it when negative); `RawHeader::sample_time_ns` computes this. The trigger sample is in a block when `first ≤ 0 < first + n`. Numbering samples keeps pre-trigger data exact without a signed timestamp, and keeps sample times exact at any rate.

## Signals

Signal ids, shared by the pin map, edge records and raw samples: 0 CLK, 1 DO, 2 DI, 3 CS, 4 INT, 5 EXTIN, 6 SPARE0, 7 SPARE1. Other ids are kept and shown as `sigN`.

## A capture, end to end

```text
host                                     device
00                                       (decoder starts clean)
GetInfo(1.0)               seq 0  ->
                                  <-     DeviceInfo(to_seq 0)              seq 40
GetStatus                  seq 1  ->     (host notes t0)
                                  <-     Status(to_seq 1, device 5.000 s)  seq 41   (host notes t1)
Arm(CS falling, 30 s,      seq 2  ->
    max duration 60 s)
                                  <-     Armed(to_seq 2, device 5.010 s)   seq 42
                                  <-     Triggered(device 6.214 s)         seq 43   capture time 0
                                  <-     Record(transaction, +0 ns)        seq 44
                                  <-     Record(overflow, lost 3)          seq 45
                                  <-     RecordPart x 3 (large transfer)   seq 46-48
                                  <-     Finished(limit, ...)              seq 49
```

The trigger came 1.204 s after arming. Its wall-clock time is (t0 + t1) / 2 + 1.214 s.

## Robustness

The `sp1der-proto` decoders never panic and never allocate. Every problem is an error value:

- frame errors (`FrameError`): too long for the buffer, broken COBS, too short, CRC mismatch. None is fatal; the decoder resyncs at the next delimiter;
- payload errors (`DecodeError`): truncated, length mismatch, a value outside its range, invalid UTF-8, unknown host message type, incompatible major version. A device answers a command it cannot decode with `Error` `Malformed`, `UnknownMessage` or `IncompatibleVersion`;
- record part errors (`AssemblyError`): a lost part (including a gap in `seq`), a record interrupted by another message, or a body over `MAX_RECORD_BODY`.

The tests in `crates/sp1der-proto/tests/protocol.rs` cover round trips of every message, every truncation, frames split at every chunk size, resync after corruption and mid-stream joins, oversized frames and records, version mismatches, `seq` gaps and duplicates, spliced records, in-place encoding against the buffered encoders, and seeded random payloads and streams.

## Limits

| Constant | Value |
| --- | --- |
| `MAX_MESSAGE_LEN` (decoded frame) | 2,048 bytes |
| `MAX_PAYLOAD_LEN` | 2,040 bytes |
| `MAX_FRAME_LEN` (on the wire, with delimiter) | 2,058 bytes |
| `MAX_RECORD_BODY_IN_MESSAGE` | 2,035 bytes |
| `MAX_PART_CHUNK` | 2,031 bytes |
| `MAX_RECORD_BODY` | 1,048,576 bytes (1 MiB) |
| `MAX_PATTERN_LEN` | 8 bytes |
| `SELF_TEST_WATCH_MS` | 100 ms |

**Overhead.** A full frame costs 10 to 18 bytes of framing: 4 header, 4 CRC, 1 delimiter, and 1 to 9 COBS bytes (1, plus 1 per 254-byte run with no zero byte). A full `Record` message adds its 5-byte record prefix: 15 to 23 bytes per 2,035 body bytes, 0.7% to 1.1%. A full `RecordPart` adds 9 bytes (prefix and offset): 19 to 27 bytes per 2,031 bytes, 0.9% to 1.3%.
