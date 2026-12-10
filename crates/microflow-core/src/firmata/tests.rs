//! Wire-level parity tests for the sans-IO Firmata client. Byte sequences are
//! hand-built from the Firmata protocol spec / `StandardFirmata` behaviour so the
//! encoders and decoder are pinned independent of any board.

use super::*;

// --- Encoders ---------------------------------------------------------------

#[test]
fn set_pin_mode_emits_pin_mode_frame_and_caches_mode() {
    let mut c = FirmataClient::new();
    assert_eq!(c.encode_set_pin_mode(13, MODE_OUTPUT), vec![PIN_MODE, 13, MODE_OUTPUT]);
    assert_eq!(c.pins[13].mode, MODE_OUTPUT);
}

#[test]
fn digital_write_builds_port_byte_from_cached_values() {
    let mut c = FirmataClient::new();
    // pin 13 is in port 1 (pins 8..=15); bit index within port is 13-8 = 5.
    let bytes = c.encode_digital_write(13, true);
    assert_eq!(bytes, vec![DIGITAL_MESSAGE | 1, 1 << 5, 0]);
    assert_eq!(c.pins[13].value, 1);

    // Setting pin 8 high too ORs both bits into the same port byte.
    let bytes = c.encode_digital_write(8, true);
    assert_eq!(bytes, vec![DIGITAL_MESSAGE | 1, (1 << 5) | (1 << 0), 0]);
}

#[test]
fn analog_write_splits_value_into_two_seven_bit_bytes() {
    let mut c = FirmataClient::new();
    // 255 = 0b1111_1111 -> lsb 0x7F, msb 0x01; pin 9 -> ANALOG_MESSAGE | 9.
    assert_eq!(c.encode_analog_write(9, 255), vec![ANALOG_MESSAGE | 9, 0x7F, 0x01]);
    assert_eq!(c.pins[9].value, 255);
}

#[test]
fn reporting_frames_match_spec() {
    let c = FirmataClient::new();
    assert_eq!(c.encode_report_analog(0, true), vec![REPORT_ANALOG, 1]);
    assert_eq!(c.encode_report_analog(3, false), vec![REPORT_ANALOG | 3, 0]);
    assert_eq!(c.encode_report_digital(1, true), vec![REPORT_DIGITAL | 1, 1]);
}

#[test]
fn i2c_frames_match_spec() {
    let c = FirmataClient::new();
    assert_eq!(
        c.encode_i2c_config(0),
        vec![START_SYSEX, I2C_CONFIG, 0, 0, END_SYSEX]
    );
    // 7-bit split (firmware decodes argv[0] + (argv[1] << 7)), NOT an 8-bit u16
    // split. 16000 -> low7 = 16000 & 0x7F = 0, next7 = 16000 >> 7 = 125. An 8-bit
    // split would (wrongly) emit [128, 62] and the board would read 8064 µs.
    assert_eq!(
        c.encode_i2c_config(16000),
        vec![START_SYSEX, I2C_CONFIG, 0, 125, END_SYSEX]
    );
    assert_eq!(
        c.encode_i2c_read(0x08, 6),
        vec![START_SYSEX, I2C_REQUEST, 0x08, I2C_MODE_READ << 3, 6, 0, END_SYSEX]
    );
    // 0xFF write byte -> low 7 bits 0x7F, high bit 0x01.
    assert_eq!(
        c.encode_i2c_write(0x08, &[0xFF]),
        vec![START_SYSEX, I2C_REQUEST, 0x08, I2C_MODE_WRITE << 3, 0x7F, 0x01, END_SYSEX]
    );
    assert_eq!(
        c.encode_i2c_stop_reading(0x08),
        vec![START_SYSEX, I2C_REQUEST, 0x08, 0b11 << 3, END_SYSEX]
    );
    // Continuous read of register 0xB4 (=180 → lsb 52, msb 1), 8 bytes, with the
    // register sent inline (firmware `argc == 6` path) so it's re-applied each cycle.
    // STOP between write and read (no repeated-start — see encode_i2c_read_continuous).
    assert_eq!(
        c.encode_i2c_read_continuous(0x29, 0xB4, 8),
        vec![START_SYSEX, I2C_REQUEST, 0x29, I2C_MODE_READ_CONTINUOUS << 3, 52, 1, 8, 0, END_SYSEX]
    );
}

#[test]
fn sampling_interval_frame_matches_spec() {
    let c = FirmataClient::new();
    // 100ms -> lsb 100, msb 0; 200ms -> lsb 72 (200 & 0x7F), msb 1.
    assert_eq!(
        c.encode_sampling_interval(100),
        vec![START_SYSEX, SAMPLING_INTERVAL, 100, 0, END_SYSEX]
    );
    assert_eq!(
        c.encode_sampling_interval(200),
        vec![START_SYSEX, SAMPLING_INTERVAL, 72, 1, END_SYSEX]
    );
}

#[test]
fn query_and_sysex_frames_match_spec() {
    let c = FirmataClient::new();
    assert_eq!(c.encode_query_firmware(), vec![START_SYSEX, REPORT_FIRMWARE, END_SYSEX]);
    assert_eq!(c.encode_query_capabilities(), vec![START_SYSEX, CAPABILITY_QUERY, END_SYSEX]);
    assert_eq!(
        c.encode_query_analog_mapping(),
        vec![START_SYSEX, ANALOG_MAPPING_QUERY, END_SYSEX]
    );
    assert_eq!(
        c.encode_sysex(0x72, &[0x01, 0x02]),
        vec![START_SYSEX, 0x72, 0x01, 0x02, END_SYSEX]
    );
}

// --- Decoder ----------------------------------------------------------------

#[test]
fn decodes_protocol_version_in_octal() {
    let mut c = FirmataClient::new();
    let msgs = c.feed(&[PROTOCOL_VERSION, 2, 5]);
    assert_eq!(msgs, vec![Message::ProtocolVersion]);
    assert_eq!(c.protocol_version, "2.5");
}

#[test]
fn capability_response_populates_pin_modes() {
    let mut c = FirmataClient::new();
    // pin0: INPUT(res1), OUTPUT(res1) | sep | pin1: ANALOG(res10) | sep | END
    let frame = [
        START_SYSEX, CAPABILITY_RESPONSE,
        MODE_INPUT, 1, MODE_OUTPUT, 1, 127,
        MODE_ANALOG, 10, 127,
        END_SYSEX,
    ];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::CapabilityResponse]);
    let modes = |pin: u8| c.profile.caps(pin).unwrap().modes.clone();
    assert_eq!(modes(0), vec![Mode { mode: MODE_INPUT, resolution: 1 }, Mode { mode: MODE_OUTPUT, resolution: 1 }]);
    assert_eq!(modes(1), vec![Mode { mode: MODE_ANALOG, resolution: 10 }]);
    assert_eq!(c.pins.len(), 2, "no phantom pin after the last 127");
}

#[test]
fn analog_mapping_response_flags_analog_pins() {
    let mut c = FirmataClient::new();
    // pin0 not analog, pin1 not analog, pin2 analog channel 0.
    let frame = [START_SYSEX, ANALOG_MAPPING_RESPONSE, 127, 127, 0, END_SYSEX];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::AnalogMappingResponse]);
    assert_eq!(c.profile.analog_channel(0), None);
    assert_eq!(c.profile.analog_channel(1), None);
    assert_eq!(c.profile.analog_channel(2), Some(0));
    assert_eq!(c.pins.len(), 3, "the mapping sizes the pin table");
}

#[test]
fn capability_response_flags_analog_pins_without_analog_mapping() {
    // The ANALOG_MAPPING_RESPONSE trails a large capability dump and is easily
    // missed during detection (observed: a Nano whose pins all came back
    // `analogChannel: -1`). A pin advertising the ANALOG mode must therefore be
    // flagged analog from the capability alone, or analog reporting is refused
    // for every analog pin and the UI can't label A0..An. Regression for a dead
    // potentiometer + missing analog pin labels.
    let mut c = FirmataClient::new();
    // pin0: INPUT/OUTPUT (digital only). pin1: ANALOG-capable. No mapping sent.
    let frame = [
        START_SYSEX,
        CAPABILITY_RESPONSE,
        MODE_INPUT, 1, MODE_OUTPUT, 1, 127,
        MODE_ANALOG, 10, 127,
        END_SYSEX,
    ];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::CapabilityResponse]);
    assert_eq!(c.profile.analog_channel(0), None, "a digital-only pin must not be flagged analog");
    assert_eq!(c.profile.analog_channel(1), Some(0), "a pin advertising ANALOG mode is analog channel 0");
}

#[test]
fn analog_message_updates_pin_14_offset_before_a_board_is_described() {
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 20];
    // No profile yet: ANALOG_MESSAGE | 0 targets the Uno's A0 == pin 14.
    let msgs = c.feed(&[ANALOG_MESSAGE, 0x10, 0x02]);
    assert_eq!(msgs, vec![Message::Analog]);
    assert_eq!(c.pins[14].value, 0x10 | (2 << 7));
}

#[test]
fn analog_message_lands_on_the_pin_the_board_maps() {
    let mut c = FirmataClient::new();
    // Three pins; the board maps channel 0 to pin 2 and channel 1 to pin 0.
    c.feed(&[START_SYSEX, CAPABILITY_RESPONSE, MODE_ANALOG, 10, 127, MODE_INPUT, 1, 127, MODE_ANALOG, 10, 127, END_SYSEX]);
    c.feed(&[START_SYSEX, ANALOG_MAPPING_RESPONSE, 1, 127, 0, END_SYSEX]);
    c.feed(&[ANALOG_MESSAGE, 7, 0, ANALOG_MESSAGE | 1, 9, 0]);
    assert_eq!(c.pins[2].value, 7);
    assert_eq!(c.pins[0].value, 9);
    // A channel past 15 arrives as EXTENDED_ANALOG.
    let mut c = FirmataClient::new();
    let mut mapping = vec![START_SYSEX, ANALOG_MAPPING_RESPONSE];
    mapping.extend((0u8..20).map(|p| if p == 19 { 17 } else { 127 }));
    mapping.push(END_SYSEX);
    c.feed(&mapping);
    c.feed(&[START_SYSEX, EXTENDED_ANALOG, 17, 0x10, 0x02, END_SYSEX]);
    assert_eq!(c.pins[19].value, 0x10 | (2 << 7));
}

#[test]
fn analog_write_past_pin_15_goes_out_as_extended_analog() {
    let mut c = FirmataClient::new();
    assert_eq!(c.encode_analog_write(44, 30), vec![START_SYSEX, EXTENDED_ANALOG, 44, 30, 0, END_SYSEX]);
    assert_eq!(
        c.encode_analog_write(3, 0x4000),
        vec![START_SYSEX, EXTENDED_ANALOG, 3, 0, 0, 1, END_SYSEX],
        "a value past 14 bits needs a third byte"
    );
    assert_eq!(c.encode_analog_write(15, 0x3FFF), vec![ANALOG_MESSAGE | 15, 0x7F, 0x7F]);
}

#[test]
fn firmware_name_recombines_seven_bit_pairs() {
    let mut c = FirmataClient::new();
    c.feed(&[START_SYSEX, REPORT_FIRMWARE, 2, 5, b'S', 0, b'F', 0, END_SYSEX]);
    assert_eq!(c.firmware_name, "SF");
    assert_eq!(c.firmware_version, "2.5");
}

#[test]
fn a_cut_sysex_frame_ends_at_the_next_status_byte() {
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 20];
    // An I2C reply that lost its tail (F7 included), then an intact analog report.
    let msgs = c.feed(&[START_SYSEX, I2C_REPLY, 0x29, 0x00, ANALOG_MESSAGE, 5, 0]);
    assert_eq!(msgs, vec![Message::Analog]);
    assert!(c.i2c_data.is_empty(), "the cut reply is dropped, not decoded");
    assert_eq!(c.pins[14].value, 5);
    // The same cut across reads: the partial waits, then yields to the next frame.
    let mut c = FirmataClient::new();
    assert!(c.feed(&[START_SYSEX, I2C_REPLY, 0x29]).is_empty(), "{:?}", c.feed(&[START_SYSEX, I2C_REPLY, 0x29]));
    let msgs = c.feed(&[START_SYSEX, I2C_REPLY, 0x29, 0, 0x14, 0, 0x11, 0, END_SYSEX]);
    assert_eq!(msgs, vec![Message::I2cReply]);
    assert_eq!(c.i2c_data[0].data, vec![0x11]);
    assert_eq!(c.pending_bytes(), 0);
}

#[test]
fn digital_message_updates_only_input_pins() {
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 8];
    for p in &mut c.pins {
        p.mode = MODE_INPUT;
    }
    c.pins[1].mode = MODE_OUTPUT; // should not be overwritten by a report
    // port 0, value 0b0000_0111 -> pins 0,1,2 high (but pin1 is OUTPUT).
    let msgs = c.feed(&[DIGITAL_MESSAGE, 0b0000_0111, 0]);
    assert_eq!(msgs, vec![Message::Digital]);
    assert_eq!(c.pins[0].value, 1);
    assert_eq!(c.pins[1].value, 0, "OUTPUT pin must not be clobbered by a digital report");
    assert_eq!(c.pins[2].value, 1);
    assert_eq!(c.pins[3].value, 0);
}

#[test]
fn digital_message_updates_pullup_pins() {
    // A simple button is wired with the internal pull-up (MODE_PULLUP); its value
    // must update from a digital port report just like bare MODE_INPUT, or the
    // button node never sees a change and looks dead. Regression for the decode
    // that only accepted MODE_INPUT.
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 8];
    c.pins[2].mode = MODE_PULLUP;
    c.pins[3].mode = MODE_OUTPUT; // output must still be ignored.
    // port 0, value 0b0000_1100 -> bits for pins 2 and 3 high.
    let msgs = c.feed(&[DIGITAL_MESSAGE, 0b0000_1100, 0]);
    assert_eq!(msgs, vec![Message::Digital]);
    assert_eq!(c.pins[2].value, 1, "PULLUP input pin must update from a digital report");
    assert_eq!(c.pins[3].value, 0, "OUTPUT pin must not be clobbered by a digital report");
}

#[test]
fn report_firmware_sets_name_and_version() {
    let mut c = FirmataClient::new();
    let frame = [START_SYSEX, REPORT_FIRMWARE, 2, 3, b'S', 0, b'F', 0, END_SYSEX];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::ReportFirmware]);
    assert_eq!(c.firmware_version, "2.3");
    assert_eq!(c.firmware_name, "SF");
}

#[test]
fn firmware_version_reads_in_decimal() {
    let mut c = FirmataClient::new();
    c.feed(&[START_SYSEX, REPORT_FIRMWARE, 2, 10, b'S', 0, END_SYSEX]);
    assert_eq!(c.firmware_version, "2.10");
}

#[test]
fn i2c_reply_decodes_address_register_and_data() {
    let mut c = FirmataClient::new();
    let frame = [
        START_SYSEX, I2C_REPLY,
        0x08, 0, // address
        0x00, 0, // register
        0x42, 0, // data[0]
        0x13, 0, // data[1]
        END_SYSEX,
    ];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::I2cReply]);
    assert_eq!(c.i2c_data.len(), 1);
    assert_eq!(c.i2c_data[0].address, 0x08);
    assert_eq!(c.i2c_data[0].register, 0x00);
    assert_eq!(c.i2c_data[0].data, vec![0x42, 0x13]);
}

#[test]
fn string_data_decodes_ascii_diagnostics() {
    let mut c = FirmataClient::new();
    // "Hi" as Firmata 7-bit (lsb, msb) pairs — the shape of an I2C error string.
    let frame = [START_SYSEX, STRING_DATA, b'H', 0, b'i', 0, END_SYSEX];
    let msgs = c.feed(&frame);
    assert_eq!(msgs, vec![Message::StringData]);
    assert_eq!(c.strings, vec!["Hi".to_string()]);
}

// --- Framing ----------------------------------------------------------------

#[test]
fn buffers_partial_message_across_feeds() {
    let mut c = FirmataClient::new();
    assert_eq!(c.feed(&[PROTOCOL_VERSION, 2]), vec![]);
    assert_eq!(c.pending_bytes(), 2);
    assert_eq!(c.feed(&[5]), vec![Message::ProtocolVersion]);
    assert_eq!(c.protocol_version, "2.5");
    assert_eq!(c.pending_bytes(), 0);
}

#[test]
fn resyncs_past_a_stray_leading_byte() {
    let mut c = FirmataClient::new();
    // A stray data byte (0x00) before a valid version message is dropped.
    let msgs = c.feed(&[0x00, PROTOCOL_VERSION, 2, 5]);
    assert_eq!(msgs, vec![Message::ProtocolVersion]);
    assert_eq!(c.protocol_version, "2.5");
}

#[test]
fn parses_multiple_messages_in_one_feed() {
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 20];
    let mut stream = Vec::new();
    stream.extend_from_slice(&[PROTOCOL_VERSION, 2, 5]);
    stream.extend_from_slice(&[ANALOG_MESSAGE, 1, 0]);
    stream.extend_from_slice(&[START_SYSEX, REPORT_FIRMWARE, 2, 3, b'S', 0, b'F', 0, END_SYSEX]);
    let msgs = c.feed(&stream);
    assert_eq!(
        msgs,
        vec![Message::ProtocolVersion, Message::Analog, Message::ReportFirmware]
    );
    assert_eq!(c.firmware_name, "SF");
}

#[test]
fn incomplete_sysex_waits_for_end_marker() {
    let mut c = FirmataClient::new();
    assert_eq!(c.feed(&[START_SYSEX, REPORT_FIRMWARE, 2, 3]), vec![]);
    assert!(c.pending_bytes() > 0);
    assert_eq!(c.feed(&[b'S', 0, b'F', 0, END_SYSEX]), vec![Message::ReportFirmware]);
    assert_eq!(c.firmware_name, "SF");
}

#[test]
fn chunking_never_changes_the_parse() {
    // The cursor + resumable sysex scan must make framing independent of how
    // the transport happens to split the stream, including a sysex frame cut
    // mid-frame (chunk 1 and 4 both land inside one).
    let mut stream = Vec::new();
    stream.extend_from_slice(&[PROTOCOL_VERSION, 2, 5]);
    stream.extend_from_slice(&[ANALOG_MESSAGE, 1, 0]);
    stream.extend_from_slice(&[START_SYSEX, REPORT_FIRMWARE, 2, 3, b'S', 0, b'F', 0, END_SYSEX]);
    stream.extend_from_slice(&[DIGITAL_MESSAGE, 0b0000_0111, 0]);
    stream.extend_from_slice(&[START_SYSEX, I2C_REPLY, 0x08, 0, 0, 0, 0x42, 0, END_SYSEX]);
    stream.extend_from_slice(&[ANALOG_MESSAGE, 2, 0]);

    let expected = vec![
        Message::ProtocolVersion,
        Message::Analog,
        Message::ReportFirmware,
        Message::Digital,
        Message::I2cReply,
        Message::Analog,
    ];

    for chunk in 1..=stream.len() {
        let mut c = FirmataClient::new();
        c.pins = vec![Pin::default(); 20];
        let msgs: Vec<Message> = stream.chunks(chunk).flat_map(|c2| c.feed(c2)).collect();
        assert_eq!(msgs, expected, "chunk size {chunk}");
        assert_eq!(c.pending_bytes(), 0, "chunk size {chunk}");
        assert_eq!(c.protocol_version, "2.5");
        assert_eq!(c.firmware_name, "SF");
        assert_eq!(c.pins[14].value, 2);
        assert_eq!(c.i2c_data.len(), 1, "chunk size {chunk}");
        assert_eq!(c.i2c_data[0].data, vec![0x42]);
    }
}

#[test]
fn sysex_scan_resumes_across_feeds() {
    // A frame dribbled in one byte at a time still parses, and the buffer is
    // drained the moment it completes.
    let frame = [START_SYSEX, STRING_DATA, b'H', 0, b'i', 0, END_SYSEX];
    let mut c = FirmataClient::new();
    for (i, b) in frame.iter().enumerate() {
        let msgs = c.feed(&[*b]);
        if i + 1 == frame.len() {
            assert_eq!(msgs, vec![Message::StringData]);
            assert_eq!(c.pending_bytes(), 0);
        } else {
            assert_eq!(msgs, vec![]);
            assert_eq!(c.pending_bytes(), i + 1);
        }
    }
    assert_eq!(c.strings, vec!["Hi".to_string()]);
}

/// A sysex whose `END_SYSEX` never arrives must not grow the buffer without
/// limit nor hold the reports behind it forever.
#[test]
fn an_unterminated_sysex_is_given_up_past_the_bound() {
    let mut c = FirmataClient::new();
    c.pins = vec![Pin::default(); 8];
    c.feed(&[START_SYSEX, STRING_DATA]);
    // Data bytes only: nothing in them closes the frame or starts another.
    for _ in 0..(MAX_PENDING_BYTES / 64 + 2) {
        assert!(c.feed(&[0x41; 64]).is_empty(), "{:?}", c.feed(&[0x41; 64]));
        assert!(c.pending_bytes() <= MAX_PENDING_BYTES, "buffer stays bounded");
    }
    assert!(c.take_dropped_bytes() > 0);
    assert_eq!(c.take_dropped_bytes(), 0, "taking resets the count");
    // The stream is live again: the next report parses.
    assert_eq!(c.feed(&[DIGITAL_MESSAGE, 0x04, 0x00]), vec![Message::Digital]);
    assert_eq!(c.pins[2].value, 1);
}

/// `F0 6F F7` — an `EXTENDED_ANALOG` with no channel — sliced `buf[3..2]` and
/// panicked; any line noise could take down the runtime that way.
#[test]
fn a_bare_extended_analog_frame_is_skipped_not_a_panic() {
    let mut c = FirmataClient::new();
    assert!(c.feed(&[START_SYSEX, EXTENDED_ANALOG, END_SYSEX]).is_empty(), "{:?}", c.feed(&[START_SYSEX, EXTENDED_ANALOG, END_SYSEX]));
    assert!(c.feed(&[START_SYSEX, REPORT_FIRMWARE, END_SYSEX]).is_empty(), "{:?}", c.feed(&[START_SYSEX, REPORT_FIRMWARE, END_SYSEX]));
    assert!(c.feed(&[START_SYSEX, I2C_REPLY, 1, END_SYSEX]).is_empty(), "{:?}", c.feed(&[START_SYSEX, I2C_REPLY, 1, END_SYSEX]));
    assert_eq!(c.feed(&[PROTOCOL_VERSION, 2, 5]), vec![Message::ProtocolVersion]);
}

/// Nothing the wire can deliver panics the decoder: every known message cut
/// at every byte (and followed by every other), plus thousands of seeded
/// random streams, fed whole, a byte at a time and in random chunks, to a
/// codec with no board described and to one describing a Mega.
#[test]
fn no_byte_stream_panics_the_decoder() {
    use super::sim::noise::{hostile_streams, Noise};
    use super::sim::{BoardLayout, SimBoard};

    let mut mega = SimBoard::new(BoardLayout::mega2560());
    let mut described = FirmataClient::new();
    described.feed(&mega.take_output());
    mega.receive(&described.encode_query_capabilities());
    mega.receive(&described.encode_query_analog_mapping());
    described.feed(&mega.take_output());
    let profile = described.profile.clone();

    let mut noise = Noise::new(0x5EED_F1A7);
    for stream in hostile_streams(0xC0DE_C0DE, 4000) {
        for describe in [false, true] {
            let fresh = || {
                let mut c = FirmataClient::new();
                if describe {
                    c.set_profile(profile.clone());
                }
                c
            };
            fresh().feed(&stream);
            let mut bytewise = fresh();
            for b in &stream {
                bytewise.feed(std::slice::from_ref(b));
            }
            let mut chunked = fresh();
            let mut rest = stream.as_slice();
            while !rest.is_empty() {
                let (chunk, tail) = rest.split_at(1 + noise.below(rest.len()));
                chunked.feed(chunk);
                rest = tail;
            }
            assert!(chunked.pending_bytes() <= MAX_PENDING_BYTES + stream.len());
        }
    }
}

/// A reset in the middle of a frame: the frame's `F7` never arrives and the
/// boot announcement follows it. The announcement must still decode as a
/// `ReportFirmware`, or the runtime never learns the board rebooted.
#[test]
fn an_announcement_after_a_frame_cut_by_a_reset_still_decodes() {
    let announce = [PROTOCOL_VERSION, 2, 5, START_SYSEX, REPORT_FIRMWARE, 2, 5, b'S', 0, END_SYSEX];
    for cut in [
        vec![START_SYSEX, STRING_DATA, 0x41, 0x00],
        vec![START_SYSEX, I2C_REPLY, 0x29, 0x00, 0x14, 0x00, 0x11],
    ] {
        let mut c = FirmataClient::new();
        let mut parsed = c.feed(&cut);
        parsed.extend(c.feed(&announce));
        assert!(parsed.contains(&Message::ReportFirmware), "after {cut:02X?}: {parsed:?}");
        assert!(c.i2c_data.is_empty() && c.strings.is_empty(), "the cut frame is dropped, not parsed");
    }
}

#[test]
fn i2c_stream_frames_carry_register_length_and_interval() {
    let c = FirmataClient::new();
    // argc 8: address, mode 0b10, register, length, interval — each 7-bit pairs.
    assert_eq!(
        c.encode_i2c_stream(0x68, 0x3B, 14, 200),
        vec![START_SYSEX, I2C_REQUEST, 0x68, 0x10, 0x3B, 0x00, 14, 0x00, 0xC8 & 0x7F, 0xC8 >> 7, END_SYSEX]
    );
    // The interval clamps to what two 7-bit bytes hold, and never 0.
    let frame = c.encode_i2c_stream(0x68, 0x3B, 6, 100_000);
    assert_eq!(&frame[8..10], &[0x7F, 0x7F]);
    assert_eq!(&c.encode_i2c_stream(0x68, 0x3B, 6, 0)[8..10], &[1, 0]);
    // A register past 127 still splits into 7-bit halves.
    assert_eq!(&c.encode_i2c_stream(0x29, 0xB4, 8, 50)[4..6], &[0x34, 0x01]);
}

#[test]
fn an_i2c_stream_stops_by_address_and_register() {
    let c = FirmataClient::new();
    assert_eq!(
        c.encode_i2c_stop_stream(0x68, 0x43),
        vec![START_SYSEX, I2C_REQUEST, 0x68, 0x18, 0x43, 0x00, END_SYSEX]
    );
}

#[test]
fn i2c_config_with_a_clock_appends_it_to_the_delay() {
    let c = FirmataClient::new();
    assert_eq!(
        c.encode_i2c_config_clock(16_000, 400),
        vec![START_SYSEX, I2C_CONFIG, 0x00, 0x7D, 0x10, 0x03, END_SYSEX], "16000 µs, 400 kHz"
    );
    // The stock frame is its prefix: stock firmware reads the delay and stops.
    assert_eq!(c.encode_i2c_config_clock(0, 100)[..4], c.encode_i2c_config(0)[..4]);
}

#[test]
fn a_baud_request_round_trips_through_the_board_answer() {
    let mut c = FirmataClient::new();
    let request = c.encode_baud_request(250_000);
    assert_eq!(request, vec![START_SYSEX, MICROFLOW_BAUD, 0x10, 0x21, 0x0F, END_SYSEX]);
    // The board answers with the same frame.
    assert_eq!(c.feed(&request), vec![Message::BaudAck]);
    assert_eq!(c.baud_ack, Some(250_000));
    c.feed(&c.encode_baud_request(0));
    assert_eq!(c.baud_ack, Some(0), "native USB: nothing to switch");
    // A cut answer is not an answer.
    let mut c = FirmataClient::new();
    assert_eq!(c.feed(&[START_SYSEX, MICROFLOW_BAUD, 0x10, END_SYSEX]), Vec::<Message>::new());
    assert_eq!(c.baud_ack, None);
}

#[test]
fn discarding_pending_bytes_keeps_what_was_decoded() {
    let mut c = FirmataClient::new();
    c.feed(&c.encode_baud_request(250_000));
    c.feed(&[START_SYSEX, 0x12, 0x34]);
    assert_eq!(c.pending_bytes(), 3);
    c.discard_pending();
    assert_eq!(c.pending_bytes(), 0);
    assert_eq!(c.baud_ack, Some(250_000));
    assert_eq!(c.feed(&[0xE0, 0x01, 0x00]), vec![Message::Analog], "decoding goes on");
}
