//! Linux FunctionFS v2 wire format. Keep the layouts independent of host
//! alignment and write each registration block in a single syscall.
use super::transport::transfer;
use crate::config::DATA_DIR;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{CStr, CString},
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

fn descriptors() -> Vec<u8> {
    // DESCRIPTORS_MAGIC_V2, length, FS|HS|SS, three descriptor counts.
    let mut data: Vec<_> = [3u32, 0, 7, 3, 3, 5]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    for size in [64u16, 512, 1024] {
        data.extend([9, 4, 0, 0, 2, 0xff, 0x42, 1, 1]); // ADB interface
        for address in [1, 0x82] {
            let [lo, hi] = size.to_le_bytes();
            data.extend([7, 5, address, 2, lo, hi, 0]);
            if size == 1024 {
                data.extend([6, 48, 0, 0, 0, 0]);
            } // SS companion
        }
    }
    let len = data.len() as u32;
    data[4..8].copy_from_slice(&len.to_le_bytes());
    data
}
fn strings() -> Vec<u8> {
    let mut data: Vec<_> = [2u32, 22, 1, 1]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    data.extend(0x409u16.to_le_bytes());
    data.extend(b"ADB\0");
    data
}

pub(super) fn mountpoint() -> std::path::PathBuf {
    Path::new(DATA_DIR).join("usb-ffs")
}

pub(super) fn prepare_mountpoint(dir: &Path) -> io::Result<()> {
    // Reboot unmounts FunctionFS without necessarily running our cleanup.
    // Under usb.lock, rmdir recovers an empty directory but refuses symlinks,
    // live mount points and non-empty directories.
    match fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_dir(dir)?;
            fs::create_dir(dir)
        }
        result => result,
    }
}

// Only the mount containing the target controls propagation of a new
// submount. Some systems already have a separate mount below /data.
fn parent_mount<'a>(dir: &'a Path, mounts: &str) -> Result<&'a Path> {
    dir.ancestors()
        .skip(1)
        .take_while(|p| p.starts_with("/data"))
        .find(|p| {
            mounts
                .lines()
                .any(|line| line.split_ascii_whitespace().nth(4) == p.to_str())
        })
        .context("no existing /data mount for FunctionFS isolation")
}

fn isolate(dir: &Path) -> Result<()> {
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error()).context("unshare FunctionFS mount namespace");
    }
    let mounts = fs::read_to_string("/proc/thread-self/mountinfo")?;
    let parent = parent_mount(dir, &mounts)?;
    let target = CString::new(parent.as_os_str().as_bytes())?;
    if unsafe {
        libc::mount(
            std::ptr::null(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_PRIVATE,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("make {} private", parent.display()));
    }
    Ok(())
}

fn mount(name: &str, dir: &Path) -> Result<()> {
    let source = CString::new(name)?;
    let target = CString::new(dir.as_os_str().as_bytes())?;
    if unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            c"functionfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("mount private FunctionFS");
    }
    Ok(())
}

// Use the Linux mount API directly so this also works on Bionic versions
// without libc wrappers. The resulting fd is never attached with move_mount.
fn detached(instance: &str) -> io::Result<File> {
    // linux/mount.h. libc exports the syscall numbers on Android, but
    // not these UAPI values. CLOEXEC here differs from O_CLOEXEC.
    const FSOPEN_CLOEXEC: libc::c_uint = 1;
    const FSMOUNT_CLOEXEC: libc::c_uint = 1;
    const FSCONFIG_SET_STRING: libc::c_uint = 1;
    const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
    const MOUNT_ATTR_NOSUID: libc::c_uint = 2;
    const MOUNT_ATTR_NODEV: libc::c_uint = 4;
    const MOUNT_ATTR_NOEXEC: libc::c_uint = 8;
    let source = CString::new(instance)?;
    let fd = unsafe { libc::syscall(libc::SYS_fsopen, c"functionfs".as_ptr(), FSOPEN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let context = unsafe { File::from_raw_fd(fd as _) };
    for (command, key, value) in [
        (FSCONFIG_SET_STRING, c"source".as_ptr(), source.as_ptr()),
        (FSCONFIG_CMD_CREATE, std::ptr::null(), std::ptr::null()),
    ] {
        if unsafe {
            libc::syscall(
                libc::SYS_fsconfig,
                context.as_raw_fd(),
                command,
                key,
                value,
                0,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let flags = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | MOUNT_ATTR_NOEXEC;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_fsmount,
            context.as_raw_fd(),
            FSMOUNT_CLOEXEC,
            flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as _) })
}

fn can_fallback(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::ENODEV
                | libc::EINVAL
                | libc::EPERM
                | libc::EACCES
        )
    )
}

fn endpoint(root: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            root.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) struct Endpoints {
    pub control: File,
    pub rx: File,
    pub tx: File,
}
impl Endpoints {
    pub fn private(instance: &'static str) -> Result<(Self, File)> {
        match detached(instance) {
            Ok(root) => {
                let endpoints = Self::open(&root)?;
                println!("FunctionFS: detached mount");
                return Ok((endpoints, root));
            }
            Err(e) if can_fallback(&e) => println!("FunctionFS: private namespace fallback ({e})"),
            Err(e) => return Err(e).context("create detached FunctionFS mount"),
        }
        // Retry only mount setup, never an endpoint or AUTH failure.
        std::thread::Builder::new()
            .name("usb-mount".into())
            .spawn(move || {
                let dir = mountpoint();
                prepare_mountpoint(&dir).context("prepare FunctionFS mountpoint")?;
                isolate(&dir)?;
                mount(instance, &dir)?;
                // /proc/self/ns/mnt would refer to the thread group leader.
                // Pin this thread's mount tree until the session exits.
                let namespace = File::open("/proc/thread-self/ns/mnt")?;
                Ok((Self::open(&File::open(dir)?)?, namespace))
            })?
            .join()
            .map_err(|_| anyhow::anyhow!("FunctionFS mount thread failed"))?
    }

    fn open(root: &File) -> Result<Self> {
        let mut control = endpoint(root, c"ep0", libc::O_RDWR).context("open FunctionFS ep0")?;
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        ensure!(
            unsafe { libc::fstatfs(control.as_raw_fd(), fs.as_mut_ptr()) } == 0
                && unsafe { fs.assume_init() }.f_type == 0x0a64_7361,
            "expected a FunctionFS mount"
        );
        transfer(&mut control, &descriptors()).context("register USB descriptors")?;
        transfer(&mut control, &strings()).context("register USB strings")?;
        Ok(Self {
            control,
            rx: endpoint(root, c"ep1", libc::O_RDONLY)?,
            tx: endpoint(root, c"ep2", libc::O_WRONLY)?,
        })
    }
    pub fn wait(&mut self, mut check: impl FnMut() -> Result<()>) -> Result<()> {
        // usb_functionfs_event consists of usb_ctrlrequest, type and 3 pad bytes.
        let mut event = [0u8; 12];
        loop {
            let mut p = libc::pollfd {
                fd: self.control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut p, 1, 500) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if p.revents != 0 {
                ensure!(p.revents == libc::POLLIN, "USB control endpoint closed");
                use io::Read;
                ensure!(
                    self.control.read(&mut event)? == event.len(),
                    "short FunctionFS event"
                );
                match event[8] {
                    2 => return Ok(()), // ENABLE
                    1 | 3 => bail!("USB disabled before enumeration"),
                    _ => (),
                }
            }
            check()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_covering_data_mount_is_changed() {
        let dir = mountpoint();
        let root = "1 0 0:1 / / ro shared:1 - erofs none ro\n";
        assert!(parent_mount(&dir, root).is_err());
        let data = format!("{root}2 1 0:2 / /data rw shared:2 - f2fs none rw\n");
        assert_eq!(parent_mount(&dir, &data).unwrap(), Path::new("/data"));
        let nested = format!("{data}3 2 0:3 / /data/adb rw shared:3 - tmpfs none rw\n");
        assert_eq!(parent_mount(&dir, &nested).unwrap(), Path::new("/data/adb"));
    }
    #[test]
    fn recovers_only_an_empty_mountpoint_after_reboot() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usb-ffs");
        prepare_mountpoint(&path).unwrap();
        prepare_mountpoint(&path).unwrap();
        fs::write(path.join("keep"), "keep").unwrap();
        assert!(prepare_mountpoint(&path).is_err());
        assert_eq!(fs::read(path.join("keep")).unwrap(), b"keep");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(prepare_mountpoint(&link).is_err());
        assert!(link.is_symlink());
    }
    #[test]
    fn fallback_only_for_unavailable_mount_api() {
        for code in [
            libc::ENOSYS,
            libc::EOPNOTSUPP,
            libc::ENODEV,
            libc::EINVAL,
            libc::EPERM,
            libc::EACCES,
        ] {
            assert!(can_fallback(&io::Error::from_raw_os_error(code)));
        }
        for code in [libc::EBUSY, libc::ENOMEM, libc::ENOSPC, libc::EMFILE] {
            assert!(!can_fallback(&io::Error::from_raw_os_error(code)));
        }
    }
    #[test]
    fn adb_wire_layout() {
        let bytes = descriptors();
        assert_eq!(bytes.len(), 105);
        assert_eq!(
            &bytes[..24],
            &[
                3, 0, 0, 0, 105, 0, 0, 0, 7, 0, 0, 0, 3, 0, 0, 0, 3, 0, 0, 0, 5, 0, 0, 0
            ]
        );
        for (i, sz) in [(24, 64u16), (47, 512), (70, 1024)] {
            assert_eq!(&bytes[i..i + 9], &[9, 4, 0, 0, 2, 255, 66, 1, 1]);
            for (base, addr) in [(i + 9, 1), (if sz == 1024 { i + 22 } else { i + 16 }, 130)] {
                assert_eq!(&bytes[base..base + 4], &[7, 5, addr, 2]);
                assert_eq!(&bytes[base + 4..base + 6], &sz.to_le_bytes());
                if sz == 1024 {
                    assert_eq!(&bytes[base + 7..base + 13], &[6, 48, 0, 0, 0, 0]);
                }
            }
        }
        assert_eq!(
            strings(),
            [
                2, 0, 0, 0, 22, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 9, 4, 65, 68, 66, 0
            ]
        );
    }
}
