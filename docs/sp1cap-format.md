# `.sp1cap` capture file format

Version **1.0**. A `.sp1cap` file holds one capture: a short preamble, a header of tagged fields, then binary records until the end of the file.

- Reader and writer: `crates/sp1der-core/src/sp1cap.rs`.
- Record encodings, shared with the [USB stream](usb-protocol.md): `crates/sp1der-proto/src/record.rs`. Per [AGENTS.md](../AGENTS.md) hard rule 2, record bytes are defined only there.
- The firmware and pin map field values use the same encodings as the USB `DeviceInfo` message: `crates/sp1der-proto/src/info.rs`. The other header fields are file-only and live in `sp1der-core`.

## Conventions

- All integers are little-endian.
- Timestamps are nanoseconds since the capture started (u64, about 584 years of range). For a capture from the analyzer, the capture starts at the trigger, so records keep the timestamps the device sent ([USB timebase](usb-protocol.md#timebase)).
- Strings are UTF-8, not NUL-terminated.

## Layout

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 8 | magic | `89 53 50 31 43 41 50 0a` (`\x89SP1CAP\n`). The high first byte and the newline catch 7-bit and line-ending-mangling transfers. |
| 8 | 2 | major version | `1`. Readers reject other majors. |
| 10 | 2 | minor version | `0`. Readers accept any minor of a known major. |
| 12 | 4 | header length | Bytes of header fields that follow. At most 65,536. |
| 16 | header length | header fields | See below. |
| 16 + header length | to end of file | records | See below. |

A file with no records is valid. The file ends at a record boundary; anything else is a truncated file.

## Header fields

Each field is `tag` (u16), `len` (u16), then `len` bytes of value. Fields may appear in any order, but each tag at most once. Readers keep fields with unknown tags, and record the order fields appeared in.

| Tag | Name | Value | Meaning |
| --- | --- | --- | --- |
| 1 | start time | i64 (8 bytes) | Capture start, Unix time in nanoseconds (UTC). For an analyzer capture this is the trigger's wall-clock time, as estimated by the host (accurate to about 1 ms). |
| 2 | nominal clock | u32 (4 bytes) | Nominal EXI clock the capture was set up for, in Hz. Informational only; the per-transaction clock is measured. |
| 3 | source | UTF-8 | What produced the capture, e.g. `sp1der-fw` or `synthetic seed=1`. |
| 4 | firmware | UTF-8 | Analyzer firmware version, when the capture came from hardware. The same bytes as in the device's `DeviceInfo`. |
| 5 | pin map | 2 bytes per entry | `(signal, gpio)` pairs: which analyzer GPIO sampled which signal. The same bytes as in the device's `DeviceInfo`. |

Signal ids in the pin map: 0 CLK, 1 DO, 2 DI, 3 CS, 4 INT, 5 EXTIN, 6 SPARE0, 7 SPARE1. Other ids are kept and shown as `sigN`.

All fields are optional.

## Records

Each record is a 5-byte prefix, then a body:

| Size | Field |
| --- | --- |
| 1 | kind |
| 4 | body length (u32, at most 16 MiB) |
| body length | body |

Readers skip bodies of unknown kinds (and keep them, so a file round-trips unchanged). New record kinds therefore need only a minor version bump.

The USB protocol also defines kinds `0x03` (edge), `0x04` (power) and `0x05` (raw); see [usb-protocol.md](usb-protocol.md#capture-records). The 1.0 reader keeps them as unknown records. When `sp1der-core` starts writing or interpreting them, this format becomes 1.1 and they are specified here.

### Kind 0x01: transaction

One EXI transaction: one chip-select-low window, or one clock burst when no chip select is visible.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 8 | timestamp | ns since capture start, at CS falling edge (or the first clock edge when there is no CS). |
| 8 | 4 | clock | Measured clock in Hz; 0 means unknown. |
| 12 | 1 | chip select | EXI device number on the captured channel; `0xFF` means no chip select was seen. |
| 13 | 1 | flags | Bit 0: truncated (the analyzer stopped storing bytes before the transaction ended). Other bits are reserved and preserved. |
| 14 | 4 | DO length | Bytes sent by the console. |
| 18 | 4 | DI length | Bytes sent by the device. |
| 22 | DO length | DO bytes | |
| 22 + DO length | DI length | DI bytes | |

The body length must equal 22 + DO length + DI length. The two lengths can differ: a short or empty side means that direction was not driven or not captured. Byte `i` of DO and byte `i` of DI were clocked at the same time.

### Kind 0x02: overflow

Capture data was lost here. Overflow is always reported in the stream, never silent.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | timestamp (ns since capture start) |
| 8 | 4 | transactions lost; 0 means unknown |

The body is exactly 12 bytes.

## Versioning

- **Minor** bump: new header tags, new record kinds, or new flag bits. Old readers skip or preserve them.
- **Major** bump: anything that changes the meaning or layout of existing fields. Old readers refuse the file with an "unsupported version" error.

## Round trips

Reading a file with `sp1der-core` and writing the same header and records back produces a byte-identical file:

- header fields keep their order, including unknown ones;
- an empty field (for example a present but empty pin map, or an empty firmware string) stays present;
- unknown record kinds keep their bodies;
- the minor version is kept: the writer writes the larger of the file's minor version and its own. A 1.1 file read by a 1.0 reader is written back as 1.1, which stays true because everything the reader didn't understand is preserved.

## Robustness

The reader never panics on malformed input. Every problem is an error with the byte offset where it was found:

- bad magic or unsupported major version;
- a preamble, header, record prefix or record body cut short by the end of the file;
- a header or record length over its limit (64 KiB and 16 MiB);
- a header field that overruns the header, has the wrong fixed size, is not valid UTF-8, or repeats a tag;
- a transaction whose lengths disagree with its body length, or an overflow body that is not 12 bytes.

Records before the problem are still returned. `sp1der decode` prints everything it could read (and the `--offset` to continue from, if the line limit was reached), then reports the error and exits with status 1. Record bodies are read incrementally, so a corrupt length on a short file does not allocate the full claimed size.

## Sample captures

`fixtures/` holds committed sample captures, generated by `sp1der_core::synth` (deterministic, fixed seed):

| File | Contents |
| --- | --- |
| `synthetic-basic.sp1cap` | 60 synthetic records (`#0000` to `#0059`): no-CS bursts, a 40-repeat run, a single repeat, a 32-byte block read, an overflow, a truncated 512-byte transfer, an unknown clock, and a run that ends the capture. |
| `synthetic-truncated.sp1cap` | `synthetic-basic.sp1cap` with the last 7 bytes removed, cutting the last record in half. |
| `synthetic-basic.decode.txt` | Expected `sp1der decode fixtures/synthetic-basic.sp1cap` output. |

The traffic is synthetic. It does not model any real device's protocol. Tests fail if the files drift from the generator or the decoder. After an intentional change, regenerate them with:

```sh
SP1DER_BLESS=1 cargo test -p sp1der-core --test fixtures
SP1DER_BLESS=1 cargo test -p sp1der --test decode_cli
```

## Decoded output

`sp1der decode` prints one header line, then one line per record. For example, `sp1der decode fixtures/synthetic-basic.sp1cap --offset 3 --limit 4`:

```
# sp1cap 1.0  source=synthetic seed=1  fw=-  nominal=16.0MHz  start=2026-11-30T00:00:00Z  pins=CLK:2,DO:3,DI:4,CS:5,INT:6
#0003  +26.704us  cs2  16.0MHz  out 00 00 00 00 | in 04 02 02 00
#0004  +41.439us  cs2  16.0MHz  out 80 00 00 00 | in -- -- -- --
#0005  +59.537us  cs2  x40 identical, next at +601.156us
#0045  +601.156us  cs2  16.0MHz  out 80 00 00 00 | in 00 00 00 01
-- limit of 4 lines reached; continue with --offset 46
```

- `#0003` is the record's index in the file, so it is stable under filters and paging.
- Times are relative to the capture start, in `ns`, `us`, `ms` or `s`, truncated to 3 decimals (6 for seconds).
- `cs-` means no chip select; `?MHz` means unknown clock.
- `--` marks a byte position the other direction has but this one does not.
- Long transfers show `--bytes` columns (default 16), then `+N` for the bytes not shown.
- Two or more transactions identical to the one before (same chip select, flags, DO and DI bytes; time and clock ignored) collapse into one `xN identical` line. The line ends with the time of the next shown record (`next at #N` if that record has no timestamp), `to end of capture`, or `to end of readable data` when reading stopped on an error.
- With `--cs`, other devices' traffic is hidden, so a run collapses across it.
- Overflow records print as `OVERFLOW  N transactions lost`. `--cs` keeps them, since they affect every device.
- `--offset` is a record index. Resuming inside a run prints the first record of the rest of the run in full. An offset at or past the end prints `-- offset N is past the last record (M records)`.
- The header line is bounded, because headers are untrusted: source and firmware strings show at most 64 characters, then `...(+N bytes)`; the pin map shows at most 16 entries, then `+N more`; unknown fields show only as a count. Control characters, line separators and Unicode format characters (such as bidi overrides) print as `?`.
