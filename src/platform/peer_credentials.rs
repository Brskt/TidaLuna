//! Who sent what on a unix socket, as the kernel tells it.

use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixDatagram;

/// Asks the kernel to attach the sender's credentials to what `socket` sends, and to what
/// arrives on it afterwards. Without it, `recvmsg` has no sender to check.
pub(crate) fn enable_peer_credentials(socket: &impl AsFd) -> std::io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: the option value is a `c_int` and the length passed is its own
    // size, which is the shape `SO_PASSCRED` expects. The descriptor is borrowed
    // from `socket` for the call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            std::ptr::from_ref(&on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// One datagram, plus the uid the kernel attributes it to. That comes as a control message,
/// walked by hand here: `std` still keeps its ancillary data behind nightly. The union's unread
/// `align` arm aligns the buffer for a `cmsghdr`.
pub(crate) fn recv_with_sender(
    socket: &UnixDatagram,
    buf: &mut [u8],
) -> std::io::Result<(usize, Option<u32>)> {
    #[repr(C)]
    union ControlBuffer {
        align: libc::cmsghdr,
        bytes: [u8; 64],
    }

    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut control = ControlBuffer { bytes: [0; 64] };
    // SAFETY: `msghdr` is a C struct, and the fields left alone below are the
    // ones the kernel expects to read as zero.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = std::ptr::from_mut(&mut control).cast();
    msg.msg_controllen = std::mem::size_of::<ControlBuffer>() as _;

    // SAFETY: `msg` names the two buffers above, both of which outlive this
    // call, and the descriptor belongs to `socket`.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
    if received < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut peer = None;
    // SAFETY: the receive succeeded: `msg`'s control fields describe what
    // the kernel wrote into our own buffer, and the two macros only ever
    // yield a pointer inside it, aligned for a header by the union above.
    // Each read is unaligned, which claims no more than that.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let header = std::ptr::read_unaligned(cmsg);
            if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_CREDENTIALS {
                let cred = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::ucred>());
                peer = Some(cred.uid);
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    Ok((received as usize, peer))
}
