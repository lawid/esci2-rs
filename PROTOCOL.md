# Epson network scan protocol (IS + ESC/I-2)

This document describes the protocol Epson document scanners speak over the
network: the **IS** transport on TCP port 1865 and the **ESC/I-2** command set
carried inside it. It is the specification the `esci2` crate implements.

Everything here was tested against an **Epson DS-80W**. Other models that
speak ESC/I-2 over the network are expected to behave the same way, but their
capabilities differ; always ask the scanner (`INFO`, `CAPA`) rather than
assuming.

Status markers:

- ✅ verified against a real scanner
- ⚪ specified here but not yet exercised against a real scanner
- ❓ uncertain

---

## 1. Layers

```
 host                                       scanner
 ┌───────────────────────────┐
 │ ESC/I-2  ("INFOx0000000")  │  ← commands/replies, ASCII-ish, 64-byte headers
 ├───────────────────────────┤
 │ IS transport               │  ← 12-byte "IS" frames
 ├───────────────────────────┤
 │ TCP 1865                   │
 └───────────────────────────┘
```

A session is **one persistent TCP connection**. There is no HTTP and no
polling over separate requests: the host sends requests down the socket, and
the scanner pushes unsolicited event frames (such as a panel button press)
down the same socket.

The DS-80W speaks plaintext on port 1865 ✅. Some models may offer TLS on the
same port ❓.

---

## 2. IS transport

### 2.1 Frame

All multi-byte integers are big-endian.

```
off size
 0   2   'I' 'S'                      magic
 2   1   packet type                  (see 2.2)
 3   1   data type / subtype
 4   1   flags      (0x10 in the connect reply = "timeout TLV supported")
 5   1   header size = 0x0C
 6   4   payload length
10   2   reserved = 0
12   …   payload
```

✅ Example connect reply: `49 53 80 00 10 0c 00000005 0000 | 01 04 00 00 00`

### 2.2 Packet types

H = host, S = scanner.

| type | dtype | dir | meaning | payload |
|---|---|---|---|---|
| `0x80` | 0 | S→H | **Connect reply**, sent immediately on accept ✅ | `01 04 <status> …`; status `00` = OK |
| `0x21` | 0 | H→S | **StartJob**: reserve the scanner for this host ✅ | empty, or `01 A0 04 <timeout_s u32>` if the connect reply had flags&0x10 |
| `0xA1` | 0 | S→H | StartJob / EndJob reply ✅ | `06` (ACK) |
| `0x21` | 1 | H→S | **EndJob**: release the reservation ⚪ | empty |
| `0x20` | 0 | H→S | **Data write / read request** ✅ | `len u32`, `readlen u32`, `data[len]` |
| `0xA0` | 0 | S→H | **Data reply** (the scanner's byte stream) ✅ | raw bytes |
| `0x22` | 0 | H→S | Start extended (bulk) transfer ⚪ | blocks, bytes per block, bytes in last block (u32 each) |
| `0x22` | 1 | H→S | Abort extended transfer ⚪ | 1-byte code |
| `0xA2` | – | S→H | Extended-transfer data ⚪ | raw |
| `0x10` | 0 | H→S | **Keep-alive** ⚪ | empty |
| `0x90` | 0 | S→H | **Async event** (unsolicited) ⚪ | first byte = event code (2.4) |

### 2.3 Data stream semantics ✅

The `0x20` / `0xA0` pair carries one continuous byte stream in each direction.

- A `0x20` frame writes `len` bytes and tells the scanner the host now wants
  **`readlen` more bytes**. The scanner answers with `0xA0` frames until it
  has sent exactly `readlen` bytes.
- To read without writing, send `0x20` with `len = 0, readlen = N`.
- The scanner **never sends bytes that were not requested**. Unread reply data
  stays queued, **even across TCP connections**: a session aborted in the
  middle of a reply leaves that data at the front of the next session's
  stream. To recover, issue `len = 0, readlen = 1` reads until they time out,
  which drains the queue.

### 2.4 Async event codes (`0x90` payload[0])

| code | meaning |
|---|---|
| `0x01` | **Panel "Scan" button pressed** ⚪ |
| `0x02` | scanner is closing the session ⚪ |
| `0x03` | stop scanning requested (stop button) ⚪ |
| `0x04` | stop requested ⚪ |
| `0x80` | job timed out ⚪ |
| `0xA0` | scanner-side error ⚪ |

### 2.5 Session lifecycle

```
H                                   S
 ── TCP connect :1865 ─────────────▶
 ◀──────────── 0x80 connect reply ──   status 00 = OK
 ── 0x21/0 StartJob [01 A0 04 T] ──▶
 ◀───────────────────── 0xA1 06 ───
       … 0x20 / 0xA0 ESC/I-2 traffic …
       … while idle: 0x10 keep-alive at least every 300 s;
           the scanner may push 0x90 events …
 ── 0x21/1 EndJob ─────────────────▶
 ◀───────────────────── 0xA1 06 ───
 ── TCP close ─────────────────────▶
```

Connect-reply status:

- `00`: OK ✅
- `80`: **reserved by another host** ✅. Example payload:
  `01 04 80 00 01 01 00 04 C0 A8 B2 04`; the trailing 4 bytes are the IPv4
  address of the host holding the reservation (here `192.168.178.4`).
- `81`, `82`, `FF`: busy / overflow / error; which code means which is ❓.

⚠️ If the host drops the TCP connection without sending **EndJob**, the
scanner stays reserved for that host's IP until the StartJob timeout expires,
and resets new connections in the meantime. A timeout of `0` may mean "never"
❓. **Always send EndJob, and always set a finite timeout.**

---

## 3. ESC/I-2 command layer

ESC/I-2 is the command set carried in the IS data stream (2.3).

### 3.1 Modes

Mode switches are 2-byte commands, each answered with one byte: `06` ACK or
`15` NAK.

| bytes | mode | needed for |
|---|---|---|
| `1C 58` (FS X) | control | `PARA`, `TRDT`, `IMG `, … |
| `1C 59` (FS Y) | inquiry | `INFO`, `CAPA`, `STAT` ✅ |
| `1C 5A` (FS Z) | maintenance | |

Leave a mode with `FIN x0000000`.

**Always `FIN` before switching modes.** The scanner does not answer `FS X` /
`FS Y` while it is already in a mode. The mode also **survives a dropped TCP
connection**: after an aborted session, a fresh `FS Y` gets no reply ✅. A
host should therefore send `FIN` first when it opens a session.

Not-ready replies are retried: on `#nrd BUSY` or `#nrd WUP ` the host
re-sends the same request after about 100 ms. `#nrd RSVD` means the scanner
is in use; `#nrd AFEN` means user authentication is required.

### 3.2 Request / reply framing

**Request:** a 4-character code, then `x` and 7 hex digits giving the
parameter length, then the parameter block, if any.

```
"INFO" "x0000000"                       12 bytes, no parameters
"PARA" "x00001A4" <0x1A4 bytes of parameters>
```

The host requests a 64-byte read (`readlen = 64`) with the last write of each
request.

**Reply:** a fixed **64-byte header**, NUL-padded:

```
"INFO" "x000011C" "#nrdNONE" "#---" 00…
 code   data len   header tokens…   terminator
```

The host then reads `datalen` bytes of payload with a separate read request.

Header tokens:

| token | meaning |
|---|---|
| `#err<part><factor>` | error, e.g. `#errADF PE  ` = ADF paper empty |
| `#nrd<reason>` | not-ready reason: `NONE` / `BUSY` / `WUP ` / `RSVD` / `AFEN` |
| `#pst i<width> i<dummyBytesPerLine> i<height>` | page start |
| `#pen i<width> i<height>` | page end |
| `#lft i…` | pages left |
| `#typIMGA` / `IMGB` | front / back side |
| `#atnCAN ` | user cancelled on the panel |
| `#parOK  ` / `FAIL` / `LOST` | parameter acceptance |
| `#dfi DFED` | double feed detected |
| `#---` | end of header |

### 3.3 Value encoding

Parameter and data blocks are sequences of `#KEY` (4 characters) followed by
typed values. Every primitive is 4-byte aligned, so a block can be tokenized
in 4-byte steps; only `i`/`x` (8 bytes) and `h` (4 + padded length) span more
than one word.

| prefix | format | example |
|---|---|---|
| `d` | `d` + 3 decimal digits | `d300` |
| `i` | `i` + 7 decimal digits (sign allowed) | `i0001536` |
| `x` | `x` + 7 hex digits | `x000FFFF` |
| `h` | `h` + 3 hex digits = byte length, then raw bytes **NUL-padded to a multiple of 4** | `h006DS-80W\0\0` |
| bare 4 characters | enum value | `C024`, `JPG `, `FEED` |
| `LIST` / `RANG` | list or range of the above | |

✅ Excerpt of the DS-80W's `INFO` reply (serial number elided):

```
#ADFTYPEFEED … RESOi0000600 RCVR CRST #IMXx000FFFFx000FFFF #VERh008ADF 1.21
#DSZi0001536 #DLS #SRD #EXI #JOBLISTSTD AFM CONTEND #PRDh006DS-80W #S/Nh00A…
```

This says:

- sheet-feed ADF, 600 dpi base resolution
- 1536-byte device buffer (`#DSZ`)
- push-scan ready supported (`#SRD`)
- job modes `STD`, `AFM`, `CONT`, `END`

### 3.4 Commands

| code | mode | purpose |
|---|---|---|
| `INFO` | inquiry | device info (`#ADF #FB #TPU #PRD #S/N #VER #DSZ #SRD #JOB …`) |
| `CAPA` / `CAPB` | inquiry | capabilities, front / back (`#COL #FMT #RSM #RSS #JPG #ADF …`) |
| `RESA` / `RESB` | control | read back the current parameters |
| `PARA` / `PARB` | control | **set scan parameters** |
| `STAT` | either | status (errors, paper present, …) |
| `TRDT` | control | **start the scan** |
| `IMG ` | control | **fetch the next image block**; the header carries `#pst #pen #typ #lft` |
| `CAN ` | control | cancel |
| `MECH` | control | mechanism: `#ADF LOAD` / `EJCT`, `#INI`, focus |
| `SRDY` | control | `#ON ` / `#OFF`: show "push-scan ready" on the panel |
| `JOB ` | control | job framing: `#STD` / `#CON` / `#AFM` / `#AFC` / `#END` |
| `EXI ` | inquiry | extended info |
| `AFM ` | control | auto-feeding mode |
| `FIN ` | any | leave the current mode |
| `als ` | control | admin-lock unlock |

### 3.5 Common PARA keys

| key | meaning | values |
|---|---|---|
| `#ADF` | use the ADF | sub-tokens `DPLX` (duplex), `PEDT`, `DFL0`–`DFL3` (double-feed detection off / low / high / very low) ⚪, `SKEW`, `CRP `, `OVSN`, …; sent sorted |
| `#COL` | colour format | `C024` RGB 24-bit, `C048`, `M008` gray 8-bit, `M016`, `M001` mono |
| `#FMT` | image format | `RAW `, `JPG ` |
| `#JPG` | JPEG quality | `i…` |
| `#RSM` / `#RSS` | main / sub resolution | `i0000300` |
| `#ACQ` | acquisition area | `i`left `i`top `i`width `i`height, in pixels |
| `#PAG` | pages to scan | `i0000000` = until the ADF is empty |
| `#BSZ` | max transfer block size | `i…` |
| `#GMM` | gamma | `UG10` / `UG18` / `UG22`; `UG18` for 8/16-bit, `UG10` for 1-bit, if `CAPA` lists `#GMM` ⚪ |
| `#GMT` | gamma table | channel `RED ` / `GRN ` / `BLU ` / `MONO` + `h100` (256 bytes) ⚪ |
| `#CMX` | colour matrix | `UNIT`, or `UM08` / `UM16` + 9 values; `UNIT` for colour scans ⚪ |
| `#THR` | threshold (mono) | `i…` |
| `#FLC` / `#FLA` | edge fill colour / area | `WH ` / `BK `, … |
| `#QIT` | quiet mode | `PREF` / `ON  ` / `OFF ` |
| `#APL` | client application | `ES2 ` |

Which values a scanner accepts comes from its `CAPA` reply.

**Key order matters**: some models answer `#parFAIL` when keys arrive out of
order. Send them as
`#ADF #RSM #RSS #COL #FMT #JPG #THR #GMM #GMT #CMX … #PAG #ACQ #BSZ`.

A parameter block longer than the device buffer (`INFO #DSZ`, 1536 bytes on
the DS-80W) is split over several `PARA` requests, only between keys. Each is
answered with `#parOK  ` ⚪.

`INFO #ADF` may report the measured ADF background as `BGLF` (front) / `BGLB`
(back): eight `d` values, namely R, R width, G, G width, B, B width, mono,
mono width. The values are in gamma 1.0; convert them to the gamma of the scan
(usually 1.8) before using them as a background reference for cropping or
punch-hole removal ⚪.

---

## 4. A complete scan

```
IS:  connect → StartJob
     [idle; wait for 0x90 event 0x01 when doing push-scan]
E2:  FIN x0000000     (clear any mode left over from an earlier session)
     1C 59            → 06            (inquiry)
     INFO / CAPA      → read capabilities (once)
     FIN x0000000
     1C 58            → 06            (control)
     PARA x… <#ADF… #RSM i0000300 #RSS i0000300 #COL C024 #FMT JPG  … #PAG i0000000 #ACQ …>
                      → header #parOK
     TRDT x0000000    → header (#err… if there is no paper)
     loop:
       IMG  x0000000  → 64-byte header + data
           #pst…          → new page (width / height); #typIMGA / IMGB = side
           data           → JPEG or RAW chunk; append to the current page
           #pen…          → page complete
           #lft i0000000  → no more pages → stop
           #atnCAN        → user cancelled → send CAN
           #errADF PE     → paper empty; a normal end if ≥ 1 page was scanned
     FIN x0000000
IS:  EndJob → close
```

**Push-scan** (panel button → computer):

1. Hold an IS session open. Optionally send `SRDY #SRD ON  ` so the panel
   shows that the computer is ready.
2. Wait for a `0x90` frame with payload `01`.
3. Run the scan sequence above.
4. While idle, send a `0x10` keep-alive at least every 5 minutes.

---

## 5. Implementations

- `esci2/`: the Rust protocol crate (std only), with a fake scanner
  (`esci2::mock`) for tests.
- `esci2-scan/`: CLI (`info`, `status`, `listen [--exec]`, `scan`, `process`,
  `pdf`); `esci2-daemon/`: daemon that scans on panel button presses;
  `esci2-tui/`: interactive front-end. See [README.md](README.md).

## 6. Open questions

- How to recover a scanner left in ESC/I-2 mode by a dead session: is a blind
  `FIN` always enough, or must the host wait for the job timeout?
- The exact meaning of connect statuses `81` / `82` / `FF`, and the full
  connect-reply TLV layout.
- Whether `0x90` events arrive on an idle connection without a StartJob.
- When TLS is used, and by which models.
- Extended transfer (`0x22`) payload byte order (assumed big-endian like the
  rest).
