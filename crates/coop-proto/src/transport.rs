//! Nonblocking packet I/O. Tests can drive the production session loops
//! with a deterministic link while preserving the full wire encoding.
use std::io;
use std::net::{SocketAddr, UdpSocket};

pub trait Datagram {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize>;
    fn recv_from(&self, bytes: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
}

impl Datagram for UdpSocket {
    fn send_to(&self, bytes: &[u8], target: SocketAddr) -> io::Result<usize> {
        UdpSocket::send_to(self, bytes, target)
    }

    fn recv_from(&self, bytes: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        UdpSocket::recv_from(self, bytes)
    }
}
