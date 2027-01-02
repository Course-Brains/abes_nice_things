use crate::MaxVec;
use crate::from_binary::Result;
use crate::from_binary::err;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
use std::net::UdpSocket;
use std::num::NonZeroU32;
use std::time::Duration;

const MAX_PACKET_SIZE: usize = 1028;
const STUN_DIRECTORY: &str = "~/abes_nice_things/stun";
// Priority of servers is:
//  1) unknown
//  2) known good
//  3) known bad (stun error recieved)
//  4) known bad (dns fail)
//  5) known bad (timeout)
const UNKNOWN_FILE: &str = "~/abes_nice_things/stun/unknown";
const GOOD_FILE: &str = "~/abes_nice_things/stun/good";
const STUN_ERROR_FILE: &str = "~/abes_nice_things/stun/stun_error";
const DNS_FAIL_FILE: &str = "~/abes_nice_things/stun/dns_fail";
const TIMEOUT_FILE: &str = "~/abes_nice_things/stun/timeout";

/// Run stun on multiple servers prioritizing historically faster ones and recategorizing the ones
/// tried. Will run until the given number of consequtive given socket addresses are in agreement
/// (ignoring no responses)
pub fn stun(socket: &mut UdpSocket, consequtive_agreement_required: usize) -> Result<SocketAddr> {
    // First we create the directory if needed
    std::fs::create_dir_all(STUN_DIRECTORY)?;

    let open = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .append(false)
        .clone();
    let mut file = open.clone().open(UNKNOWN_FILE)?;
    let mut file_discriminant = ServerCategory::Unknown;

    let mut found_socket_addr = None;
    let mut agreement_count = 0;

    loop {
        let server = loop {
            file.lock()?;
            // both \n and start of file need to be treated as delimiters
            let mut server = Vec::new();
            let mut buf = [0];

            let len = file.metadata()?.len();
            if len <= 1 {
                break server;
            }
            file.seek(SeekFrom::Start(len - 2))?;
            file.read_exact(&mut buf)?;
            file.set_len(len - 1)?;
            if buf[0] == b'\n' {
                break server;
            }
            server.push(buf[0]);
        };
        file.unlock()?;
        if server.len() <= 1 {
            // we could not find what we needed in this priority, go to the next
            if let Some(new_disc) = file_discriminant.next_lower_priority() {
                file_discriminant = new_disc;
            } else {
                break err(ErrorKind::NotFound, "Could not get external socket address");
            }
            file = open.open(file_discriminant.path())?;
        }
        let Ok(server) = String::from_utf8(server) else {
            return err(ErrorKind::InvalidData, "Non utf8 server found in file");
        };

        // we need to try the server and figure out which file to put it in
        let new_category = match try_stun_server(socket, &server) {
            Ok(socket_addr) => {
                if Some(socket_addr) != found_socket_addr {
                    found_socket_addr = Some(socket_addr);
                    agreement_count = 0;
                } else {
                    agreement_count += 1;
                }
                if agreement_count > consequtive_agreement_required {
                    return Ok(socket_addr);
                } else {
                    ServerCategory::Good
                }
            }
            Err(error) => {
                // We need to get the file to put the server in
                match error.kind() {
                    // If stun fails in a normal way then it will give not found
                    ErrorKind::NotFound => ServerCategory::StunError,
                    // Timeout and all other errors will be put in the timeout file as it is the
                    // lowest priority. This way we never lose a server.
                    ErrorKind::TimedOut | _ => ServerCategory::TimeoutFail,
                    // Not sure what dns failure uses
                }
            }
        };
        let mut new_file = open.clone().append(true).open(new_category.path())?;
        new_file.lock()?;
        writeln!(new_file, "{}", server)?;
        new_file.unlock()?;

        if agreement_count > consequtive_agreement_required {
            return Ok(found_socket_addr.unwrap());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum ServerCategory {
    Unknown,
    Good,
    StunError,
    DNSFail,
    TimeoutFail,
}
impl ServerCategory {
    const fn path(self) -> &'static str {
        match self {
            Self::Unknown => UNKNOWN_FILE,
            Self::Good => GOOD_FILE,
            Self::StunError => STUN_ERROR_FILE,
            Self::DNSFail => DNS_FAIL_FILE,
            Self::TimeoutFail => TIMEOUT_FILE,
        }
    }
    const fn next_lower_priority(self) -> Option<Self> {
        Some(match self {
            Self::Unknown => Self::Good,
            Self::Good => Self::StunError,
            Self::StunError => Self::DNSFail,
            Self::DNSFail => Self::TimeoutFail,
            Self::TimeoutFail => return None,
        })
    }
}

/// Currently does not allow v6 addresses
pub fn try_stun_server<A: ToSocketAddrs>(socket: &mut UdpSocket, server: A) -> Result<SocketAddr> {
    let reset_timeout = socket.read_timeout()?;
    let header = Header::new(MessageClass::Request, MessageMethod::Binding, 0);
    let mut karn = KarnState::new();
    let response = exchange(
        socket,
        &mut karn,
        header,
        &[],
        server.to_socket_addrs()?.next().unwrap(),
    )?;
    let (_header, attributes) = bytes_to_data(&response)?;

    // Get the address from the attributes if it is available. If xor address is available then use
    // that, if it isn't then use regular address, if neither then Err
    let mut address = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut port = 0;
    for attribute in attributes.into_iter() {
        if let Attribute::XorMappedAddress { family, port } = attribute {
            socket.set_read_timeout(reset_timeout);
            return Ok(SocketAddr::new(family, port));
        } else if let Attribute::MappedAddress {
            family,
            port: new_port,
        } = attribute
        {
            address = family;
            port = new_port
        }
    }
    socket.set_read_timeout(reset_timeout)?;
    if address.is_unspecified() {
        return err(ErrorKind::NotFound, "Could not get address infomation");
    }
    Ok(SocketAddr::new(address, port))
}

/// Exchange two packets between this computer and the recipient using karn's algorithm to handle
/// retransmission and ensuring that the correct packet is returned
fn exchange(
    socket: &mut UdpSocket,
    karn: &mut KarnState,
    header: Header,
    data: &[u8],
    server: SocketAddr,
) -> Result<MaxVec<u8, MAX_PACKET_SIZE>> {
    let mut packet = Vec::from(header.assemble());
    packet.extend_from_slice(data);
    if packet.len() > MAX_PACKET_SIZE {
        return err(
            ErrorKind::InvalidInput,
            format!(
                "Attempted to send packet above maximum size\n{} > {MAX_PACKET_SIZE}",
                packet.len()
            ),
        );
    }
    karn.log_new_packet();
    let start = std::time::Instant::now();
    'back_off: while let Some(timeout) = karn.get_timeout() {
        socket.set_read_timeout(Some(timeout))?;
        let mut packet: MaxVec<u8, 1028> = MaxVec::new();
        for byte in header.assemble().iter().chain(data.iter()) {
            packet.push(*byte).unwrap();
        }
        socket.send_to(packet.as_slice(), &server)?;
        let buf = loop {
            let mut buf = MaxVec::new();
            assert!(buf.is_empty());
            let packet_start = std::time::Instant::now();
            // SAFETY: We are setting the len properly
            let status = socket.recv(unsafe { buf.as_unfilled_slice_mut() });
            let packet_elapsed = packet_start.elapsed();
            match status {
                Ok(written) => unsafe { buf.set_len(written) },
                Err(error) => {
                    // Timing out gives either of these depending on the system
                    if error.kind() == ErrorKind::TimedOut || error.kind() == ErrorKind::WouldBlock
                    {
                        karn.log_retransmit();
                        continue 'back_off;
                    }
                }
            }
            if buf.len() < 20 {
                return err(
                    ErrorKind::InvalidData,
                    format!("Too small header: {:?}", buf.as_slice()),
                );
            }
            if let Ok(packet_header) = Header::from_data(*((*buf)[0..20]).as_array().unwrap())
                && packet_header.transaction_id == header.transaction_id
            {
            } else {
                eprintln!("recieved wrong packet");
                // Wrong packet, continue reading
                socket.set_read_timeout(Some(timeout.saturating_sub(packet_elapsed)))?;
                continue;
            }
            break buf;
        };
        // If we get here then the read succeeded
        karn.log_received(start.elapsed());
        return Ok(buf);
    }

    err(ErrorKind::TimedOut, "Exceded maximum retries allowed")
}
// Only will include parsable attributes and will ignore all others
fn bytes_to_data(bytes: &[u8]) -> Result<(Header, Vec<Attribute>)> {
    if bytes.len() < 20 || !bytes.len().is_multiple_of(4) {
        return err(ErrorKind::InvalidData, "Invalid packet given as bytes");
    }
    let header = Header::from_data(*bytes[0..20].as_array().unwrap())?;
    let mut attributes = Vec::new();
    let mut index = 20;
    while index + 1 < bytes.len() {
        let (attribute, bytes_used) = Attribute::from_bytes(&bytes[index..], &header);
        if let Ok(attribute) = attribute {
            attributes.push(attribute);
        }
        index += bytes_used;
    }
    Ok((header, attributes))
}

struct KarnState {
    round_trip_time_estimate: Duration,
    back_off_mult: NonZeroU32,
    retransmit_count: u16,
}
impl KarnState {
    const ALPHA: f32 = 0.875;
    const BETA: f32 = 2.0;
    const TIMEOUT_THRESHOLD: u16 = 4;
    fn new() -> KarnState {
        KarnState {
            // Default timeout of 1 second as described by RFC-6298
            round_trip_time_estimate: Duration::from_millis(500),
            back_off_mult: NonZeroU32::new(1).unwrap(),
            retransmit_count: 0,
        }
    }
    fn get_timeout(&self) -> Option<Duration> {
        // Times out after 32 consequtive failures
        if self.retransmit_count < Self::TIMEOUT_THRESHOLD {
            // Rounding up to 1 second as described in RFC-6298
            // Maximum of one minute as also described
            Some(
                (self.round_trip_time_estimate.mul_f32(Self::BETA) * self.back_off_mult.get())
                    .max(Duration::from_secs(1))
                    .min(Duration::from_secs(60)),
            )
        } else {
            None
        }
    }
    fn log_retransmit(&mut self) {
        self.retransmit_count += 1;
        // Doubling according to RFC-8489
        self.back_off_mult = self
            .back_off_mult
            .saturating_mul(NonZeroU32::new(2).unwrap());
    }
    fn log_received(&mut self, sample: Duration) {
        // We actually update the estimate
        if self.retransmit_count == 0 {
            self.round_trip_time_estimate = self.round_trip_time_estimate.mul_f32(Self::ALPHA)
                + sample.mul_f32(1.0 - Self::ALPHA);
            self.back_off_mult = NonZeroU32::new(1).unwrap();
        }
        self.retransmit_count = 0;
    }
    fn log_new_packet(&mut self) {
        self.retransmit_count = 0;
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Header {
    class: MessageClass,
    method: MessageMethod,
    message_len: u16,
    transaction_id: [u8; 12],
}
impl Header {
    const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
    fn new(class: MessageClass, method: MessageMethod, message_len: u16) -> Header {
        let mut id = [0; 12];
        crate::random::RANDOM
            .with_borrow_mut(|random| random.read_exact(&mut id))
            .unwrap();
        Header {
            class,
            method,
            message_len,
            transaction_id: id,
        }
    }
    fn assemble(&self) -> [u8; 20] {
        // first 16 are made up of the message type
        let mut out = [0; 20];

        let method = self.method.get_bytes();
        out[0] = method[0];
        out[1] = method[1];
        // The last byte of byte 1 is the most significant bit of the class
        out[0] |= self.class.most_significant();
        // The fourth bit of byte 2 is the least significant of the class
        out[1] |= self.class.least_significant() << 4;

        // Next two are the message length
        let len = self.message_len.to_be_bytes();
        out[2] = len[0];
        out[3] = len[1];

        // Next four are the cookie
        let cookie = Header::MAGIC_COOKIE;
        for i in 0..4 {
            out[i + 4] = cookie[i];
        }

        // Last 12 are the transaction id
        for i in 0..12 {
            out[i + 8] = self.transaction_id[i]
        }

        out
    }
    fn from_data(data: [u8; 20]) -> Result<Header> {
        if (data[0] & 0b1100_0000) != 0 {
            return err(
                ErrorKind::InvalidData,
                "Invalid header: First two bits were not zero",
            );
        }

        // Now for hell
        let mut class_byte = (data[0] & 0b0000_0001) << 1;
        class_byte |= (data[1] & 0b0001_0000) >> 4;
        let class = MessageClass::from_bits(class_byte)?;
        // hell part 2
        let mut method_bytes = [0, data[1] & 0b0000_1111];
        method_bytes[1] |= (data[1] & 0b1110_0000) >> 1;
        method_bytes[1] |= (data[0] & 0b0000_0010) << 6;
        method_bytes[0] |= (data[0] & 0b0011_1100) >> 2;
        let method = MessageMethod::from_bytes(method_bytes)?;

        let len = u16::from_be_bytes([data[2], data[3]]);

        if data[4..8] != Header::MAGIC_COOKIE {
            return err(
                ErrorKind::InvalidData,
                "Invalid header: magic cookie was incorrect",
            );
        }

        let transaction_id = *data[8..20].as_array().unwrap();

        Ok(Header {
            class,
            method,
            message_len: len,
            transaction_id,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
enum MessageClass {
    Request = 0b00,
    Indication = 0b01,
    Success = 0b10,
    Error = 0b11,
}
impl MessageClass {
    fn most_significant(self) -> u8 {
        self.to_u8() >> 1
    }
    fn least_significant(self) -> u8 {
        self.to_u8() & 0b1
    }
    const fn to_u8(self) -> u8 {
        unsafe { std::mem::transmute(self) }
    }
    fn from_bits(bits: u8) -> Result<Self> {
        Ok(match bits {
            0b00 => Self::Request,
            0b01 => Self::Indication,
            0b10 => Self::Success,
            0b11 => Self::Error,
            other => {
                return err(
                    ErrorKind::InvalidData,
                    format!("Got invalid message class: {other:b}"),
                );
            }
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
enum MessageMethod {
    Binding = 0x001,
}
impl MessageMethod {
    // |------|------------------|
    // B A 9 8 7   6 5 4   3 2 1 0
    //           ^C1     ^C0
    // |--------------|--------------|
    // X X B A 9 8 7 C 6 5 4 C 3 2 1 0
    fn get_bytes(self) -> [u8; 2] {
        debug_assert_eq!(self.get_raw() & 0b1111_0000_0000_0000, 0);
        let mut out = [0; 2];

        // first 2 bits are always 0 and last bit of first byte is for class
        let first_section = (self.get_raw() >> 6).to_be_bytes()[1] & 0b0011_1110;
        out[0] |= first_section;

        // 1st to 3rd bits of second byte are 2nd - 4th of raw
        let second_section = (self.get_raw().to_be_bytes()[1] & 0b0111_0000) << 1;
        out[1] |= second_section;

        // 5th through 8th of second byte are the same as input
        let third_section = self.get_raw().to_be_bytes()[1] & 0b0000_1111;
        out[1] |= third_section;

        out
    }
    fn get_raw(self) -> u16 {
        unsafe { std::mem::transmute(self) }
    }
    fn from_bytes(bytes: [u8; 2]) -> Result<MessageMethod> {
        let value = u16::from_be_bytes(bytes);
        Ok(match value {
            0x001 => Self::Binding,
            other => {
                return err(
                    ErrorKind::InvalidData,
                    format!("Invalid message method: {other:x}"),
                );
            }
        })
    }
}

enum Attribute {
    MappedAddress {
        family: IpAddr,
        port: u16,
    },
    Username,
    MessageIntegrity,
    ErrorCode {
        // The hundreds place
        code_class: u8,
        // the rest of the number
        code: u8,
        reason: String,
    },
    UnknownAttributes,
    Realm,
    Nonce,
    XorMappedAddress {
        family: IpAddr,
        port: u16,
    },
}
impl Attribute {
    fn to_bytes(&self, header: &Header) -> Result<Vec<u8>> {
        let attribute_type: u16 = match self {
            Self::MappedAddress { .. } => 0x0001,
            Self::Username => 0x0006,
            Self::MessageIntegrity => 0x0008,
            Self::ErrorCode { .. } => 0x0009,
            Self::UnknownAttributes => 0x000A,
            Self::Realm => 0x0014,
            Self::Nonce => 0x0015,
            Self::XorMappedAddress { .. } => 0x0020,
        };
        let mut out = Vec::from(attribute_type.to_be_bytes());

        // We put a placeholder for the length
        out.push(0);
        out.push(0);

        // Now we put the actual data
        match self {
            Self::MappedAddress { family, port } => {
                // first byte is 0
                out.push(0);
                // second is the family
                if family.is_ipv4() {
                    out.push(0x01);
                } else if family.is_ipv6() {
                    out.push(0x02)
                } else {
                    unimplemented!()
                }
                // third and fourth are the port
                let port = port.to_be_bytes();
                out.push(port[0]);
                out.push(port[1]);
                // with the address slapped on the back
                match family {
                    IpAddr::V4(addr) => out.extend_from_slice(addr.octets().as_slice()),
                    IpAddr::V6(addr) => out.extend_from_slice(addr.octets().as_slice()),
                }
            }
            Self::ErrorCode {
                code_class,
                code,
                reason,
            } => {
                // first two are zero
                out.push(0);
                out.push(0);
                // third is the class from 3-6
                if *code_class > 6 || *code_class < 3 {
                    return err(
                        ErrorKind::InvalidInput,
                        "Attempted to create invalid error code\n\
                    Attempted to create code with class {code_class} when only allowed from 3-6",
                    );
                }
                out.push(*code_class);
                // fourth is the remaining piece of the code
                if *code > 99 {
                    return err(
                        ErrorKind::InvalidInput,
                        "Attempted to create invalid error code\n\
                    Attempted to create code with modulus {code} when it must be <= 99",
                    );
                }
                out.push(*code);
                // The rest are the reason as UTF-8 encoded bytes with zeros at the end
                out.extend_from_slice(reason.as_bytes());
                for _ in 0..(4_usize.saturating_sub(out.len() % 4)) {
                    out.push(0);
                }
            }
            Self::XorMappedAddress { family, port } => {
                //first byte is 0
                out.push(0);
                // second is the family
                if family.is_ipv4() {
                    out.push(0x01);
                } else if family.is_ipv6() {
                    out.push(0x02)
                } else {
                    unimplemented!()
                }
                // next two are the xport which is made by xoring the port with the first two bytes
                // of the magic cookie
                let port = port.to_be_bytes();
                out.push(port[0] ^ Header::MAGIC_COOKIE[0]);
                out.push(port[1] ^ Header::MAGIC_COOKIE[1]);
                // remaining are the xaddress which is address xored with the concatenation of the
                // magic cookie and the transaction id
                let v4;
                let v6;
                let data = match family {
                    IpAddr::V4(addr) => {
                        v4 = addr.octets();
                        v4.as_slice()
                    }
                    IpAddr::V6(addr) => {
                        v6 = addr.octets();
                        v6.as_slice()
                    }
                };
                for i in 0..4 {
                    out.push(data[i] ^ Header::MAGIC_COOKIE[i]);
                }
                if family.is_ipv6() {
                    for i in 0..12 {
                        out.push(data[i + 4] ^ header.transaction_id[i]);
                    }
                }
            }
            _ => {}
        }

        // Replace the placeholder length
        let len = (out.len() as u16 - 4).to_be_bytes();
        out[2] = len[0];
        out[3] = len[1];

        assert_eq!(out.len() % 4, 0);

        Ok(out)
    }
    fn from_bytes(bytes: &[u8], header: &Header) -> (Result<Attribute>, usize) {
        if bytes.len() < 4 {
            return (err(ErrorKind::InvalidData, "Attribute too small"), 4);
        }
        // first we check the first bytes to see what attribute it is
        let attribute_id = u16::from_be_bytes(*bytes[0..2].as_array().unwrap());
        let data_len = u16::from_be_bytes(*bytes[2..4].as_array().unwrap());
        let bytes_used = 4 + data_len as usize;
        if bytes.len() < 4 + data_len as usize {
            return (
                err(ErrorKind::InvalidData, "Attribute too small"),
                bytes_used,
            );
        }
        match attribute_id {
            // Mapped address
            0x0001 => {
                // Do we even have enough data for the header
                if data_len < 4 {
                    return (
                        err(
                            ErrorKind::InvalidData,
                            "Not enough bytes for mapped address header",
                        ),
                        bytes_used,
                    );
                }
                // First byte is always 0
                if bytes[4] != 0 {
                    return (
                        err(
                            ErrorKind::InvalidData,
                            "First byte of mapped address attribute was not 0",
                        ),
                        bytes_used,
                    );
                }
                let port = u16::from_be_bytes(*bytes[6..8].as_array().unwrap());
                match bytes[5] {
                    // IPv4
                    0x01 => {
                        // 4 from family and port, 4 from the address
                        if data_len != 8 {
                            return (
                                err(
                                    ErrorKind::InvalidData,
                                    "Too few bytes given for IPv4 address",
                                ),
                                bytes_used,
                            );
                        }
                        return (
                            Ok(Attribute::MappedAddress {
                                family: IpAddr::V4(Ipv4Addr::from_octets(
                                    *bytes[8..12].as_array().unwrap(),
                                )),
                                port,
                            }),
                            bytes_used,
                        );
                    }
                    // IPv6
                    0x02 => {
                        // Same as above but with 16 byte address
                        if data_len < 20 {
                            return (
                                err(
                                    ErrorKind::InvalidData,
                                    "Too few bytes given for IPv6 address",
                                ),
                                bytes_used,
                            );
                        }
                        return (
                            Ok(Attribute::MappedAddress {
                                family: IpAddr::V6(Ipv6Addr::from_octets(
                                    *bytes[8..24].as_array().unwrap(),
                                )),
                                port,
                            }),
                            bytes_used,
                        );
                    }
                    _ => {
                        return (
                            err(
                                ErrorKind::InvalidData,
                                "address family was neither v4 nor v6",
                            ),
                            bytes_used,
                        );
                    }
                }
            }
            // Username
            //0x0006 => {}
            // Message integrity
            //0x0008 => {}
            // Error code
            0x0009 => todo!(),
            // Unknown attributes
            0x000A => todo!(),
            // Realm
            //0x0014 => {}
            // Nonce
            //0x0015 => {}
            // xor mapped address
            0x0020 => {
                if data_len < 4 {
                    return (
                        err(
                            ErrorKind::InvalidData,
                            "Not enough bytes for mapped address header",
                        ),
                        bytes_used,
                    );
                }
                // First byte is always 0
                if bytes[4] != 0 {
                    return (
                        err(
                            ErrorKind::InvalidData,
                            "First byte of mapped address attribute was not 0",
                        ),
                        bytes_used,
                    );
                }
                let xport = u16::from_be_bytes(*bytes[6..8].as_array().unwrap());
                let port = u16::from_be_bytes([
                    xport.to_be_bytes()[0] ^ Header::MAGIC_COOKIE[0],
                    xport.to_be_bytes()[1] ^ Header::MAGIC_COOKIE[1],
                ]);
                if bytes[5] == 0x01 {
                    let xaddress = *bytes[8..12].as_array().unwrap();
                    let mut address = xaddress;
                    for index in 0..4 {
                        address[index] ^= Header::MAGIC_COOKIE[index];
                    }
                    return (
                        Ok(Attribute::XorMappedAddress {
                            family: IpAddr::V4(Ipv4Addr::from_octets(address)),
                            port,
                        }),
                        bytes_used,
                    );
                } else {
                    todo!("Haven't made v6 yet")
                }
            }
            _ => {
                return (
                    err(
                        ErrorKind::Unsupported,
                        format!("Unrecognized attribute id: {attribute_id:x}"),
                    ),
                    bytes_used,
                );
            }
        }
    }
    fn as_socket_addr(&self) -> Option<SocketAddr> {
        if let Attribute::MappedAddress { family, port }
        | Attribute::XorMappedAddress { family, port } = self
        {
            Some(SocketAddr::new(*family, *port))
        } else {
            None
        }
    }
}
mod attributes {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum MappedAddressFamily {
        IPv4([u8; 4]),
        IPv6([u8; 16]),
    }
    impl MappedAddressFamily {
        pub const fn get_family(&self) -> u8 {
            match self {
                Self::IPv4(_) => 0x01,
                Self::IPv6(_) => 0x02,
            }
        }
        pub fn get_data(&self) -> &[u8] {
            match &self {
                Self::IPv4(data) => data,
                Self::IPv6(data) => data,
            }
        }
    }
}
