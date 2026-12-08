//! Whether watchman sees every change under a tree. It does not on a
//! network or shared filesystem: a file changed from another machine sends
//! this machine no event, so watchman never lists it.
//!
//! The filesystem is read with `statfs(2)`, once per device: its answer is
//! kept for the life of the process, an error is not (a device number that a
//! later mount reuses keeps the first answer). `virtiofs` shares the
//! magic number of every FUSE filesystem, so a FUSE tree is looked up in
//! `/proc/self/mountinfo`; bindfs and EdenFS pass events on and are local.
//! Other systems than Linux are taken for local.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// `statfs`'s `f_type` of the network filesystems, and of FUSE.
const MAGIC: [(u64, &str); 11] = [
    (0x6969, "nfs"),
    (0xFF53_4D42, "cifs"),
    (0xFE53_4D42, "smb3"),
    (0x517B, "smbfs"),
    (0x0102_1997, "9p"),
    (0x00C3_6400, "ceph"),
    (0x5346_414F, "afs"),
    (0x6B41_4653, "afs"),
    (0x0BD0_0BD0, "lustre"),
    (0x4750_4653, "gpfs"),
    (0x6573_5546, "fuse"),
];

/// The name of the filesystem with `statfs` magic number `f_type`; `None`
/// for one that is not a network or FUSE filesystem.
pub fn magic_name(f_type: u64) -> Option<&'static str> {
    MAGIC.iter().find(|&&(m, _)| m == f_type).map(|&(_, n)| n)
}

/// Network filesystems.
pub fn network(fs: &str) -> bool {
    let network = [
        "nfs", "nfs4", "cifs", "smb3", "smbfs", "9p", "ceph", "afs", "virtiofs", "lustre", "gpfs",
    ];
    network.contains(&fs)
}

/// Device numbers and what the filesystem on each is.
#[derive(Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Kinds(Mutex<HashMap<u64, Option<String>>>);

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Kinds {
    /// The kind kept for `dev`, else what `probe` finds, kept if it is an
    /// answer. The answer is kept per device: calls that race on a device
    /// each probe it once, and reach the same answer.
    fn of(
        &self,
        dev: u64,
        probe: impl FnOnce() -> Result<Option<String>, String>,
    ) -> Result<Option<String>, String> {
        if let Some(kind) = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&dev)
        {
            return Ok(kind.clone());
        }
        let kind = probe()?;
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.insert(dev, kind.clone());
        Ok(kind)
    }
}

/// The type of the filesystem holding canonical `root`: a name from the
/// table above or from mountinfo; `None` where it is not told apart (not
/// Linux), or is none of those.
pub fn type_of(root: &Path) -> Result<Option<String>, String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        static KINDS: std::sync::OnceLock<Kinds> = std::sync::OnceLock::new();
        let dev = std::fs::metadata(root)
            .map_err(|e| format!("cannot tell the filesystem of {} ({e})", root.display()))?
            .dev();
        KINDS
            .get_or_init(Kinds::default)
            .of(dev, || probe(root, Path::new("/proc/self/mountinfo")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        Ok(None)
    }
}

/// What `statfs` says of `root`, with the mount table where it says FUSE.
#[cfg(target_os = "linux")]
fn probe(root: &Path, mountinfo: &Path) -> Result<Option<String>, String> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())
        .map_err(|e| format!("cannot tell the filesystem of {} ({e})", root.display()))?;
    // SAFETY: an all-zero statfs is a valid value, and `path` is a C string.
    let (done, stat) = unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        (libc::statfs(path.as_ptr(), &raw mut stat), stat)
    };
    if done != 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!(
            "cannot tell the filesystem of {} ({e})",
            root.display()
        ));
    }
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let magic = u64::from(stat.f_type as u32);
    match magic_name(magic) {
        Some("fuse") => fuse_type(mountinfo, root),
        Some(name) => Ok(Some(name.to_owned())),
        None => Ok(None),
    }
}

/// The type of the FUSE filesystem holding `root`, from the mount table
/// file `mountinfo`: `virtiofs`, `fuse.bindfs`, and so on.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn fuse_type(mountinfo: &Path, root: &Path) -> Result<Option<String>, String> {
    let mounts = std::fs::read_to_string(mountinfo).map_err(|e| {
        format!(
            "cannot read {} to tell the tree's filesystem ({e})",
            mountinfo.display()
        )
    })?;
    Ok(filesystem(&mounts, root))
}

/// The type of the filesystem holding `root`, from mountinfo text: the
/// longest mount point above it, the last one mounted there.
pub fn filesystem(mountinfo: &str, root: &Path) -> Option<String> {
    let mounts = mountinfo.lines().filter_map(|line| {
        let (head, tail) = line.split_once(" - ")?;
        let point = unescape(head.split(' ').nth(4)?);
        let fs = tail.split(' ').next()?;
        root.starts_with(&point).then_some((point.len(), fs))
    });
    mounts
        .max_by_key(|&(len, _)| len)
        .map(|(_, fs)| fs.to_owned())
}

/// A mount point as mountinfo writes it, `\040` for a space.
fn unescape(field: &str) -> String {
    let mut out = Vec::new();
    let bytes = field.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes
            .get(i + 1..i + 4)
            .filter(|o| o.iter().all(u8::is_ascii_digit));
        match (bytes[i], octal) {
            (b'\\', Some(o)) => {
                out.push(o.iter().fold(0u8, |n, d| n.wrapping_mul(8) + (d - b'0')));
                i += 4;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `Ok` if watchman sees every change under canonical `root`, on a
/// filesystem of type `fs`; if not, why: it is on a network or shared
/// filesystem.
pub fn check(fs: Option<&str>, root: &Path) -> Result<(), String> {
    match fs {
        Some(fs) if network(fs) => Err(format!(
            "{} is on {fs}, a network or shared filesystem: watchman does not see \
             changes made there from other machines",
            root.display()
        )),
        _ => Ok(()),
    }
}

/// [`check`] of the filesystem [`type_of`] finds: if that fails, why it
/// is not known.
pub fn local(root: &Path) -> Result<(), String> {
    check(type_of(root)?.as_deref(), root)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn the_magic_numbers_name_the_network_filesystems() {
        for (magic, name, net) in [
            (0x6969, "nfs", true),
            (0xFF53_4D42, "cifs", true),
            (0xFE53_4D42, "smb3", true),
            (0x0102_1997, "9p", true),
            (0x00C3_6400, "ceph", true),
            (0x5346_414F, "afs", true),
            (0x6B41_4653, "afs", true),
            (0x6573_5546, "fuse", false),
        ] {
            assert_eq!(magic_name(magic), Some(name));
            assert_eq!(network(name), net, "{name}");
        }
        for ext4 in [0xEF53, 0x0102_1994, 0x5846_5342, 0x9123_683E] {
            assert_eq!(magic_name(ext4), None, "ext4, tmpfs, xfs, btrfs: {ext4:x}");
        }
    }

    #[test]
    fn the_filesystem_holding_the_tree_is_read_from_mountinfo() {
        let mountinfo = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
40 22 0:35 / /src rw,relatime shared:20 - nfs4 srv:/export rw
41 40 8:2 / /src/local rw,relatime shared:21 - ext4 /dev/sdb rw
42 22 0:40 / /mnt/my\\040eden rw,nosuid - fuse.edenfs edenfs rw
43 40 0:41 / /src rw - tmpfs tmpfs rw
44 22 0:50 / /shared rw - virtiofs share rw
";
        let fs = |root: &str| filesystem(mountinfo, Path::new(root));
        assert_eq!(fs("/home/me/linux").as_deref(), Some("ext4"));
        assert_eq!(
            fs("/src/linux").as_deref(),
            Some("tmpfs"),
            "the last mount there"
        );
        assert_eq!(
            fs("/src/local/x").as_deref(),
            Some("ext4"),
            "the longest point"
        );
        assert_eq!(fs("/mnt/my eden/x").as_deref(), Some("fuse.edenfs"));
        assert_eq!(
            fs("/srcs").as_deref(),
            Some("ext4"),
            "a path prefix is no mount"
        );
        assert_eq!(filesystem("", Path::new("/x")), None);
        for (root, net) in [("/shared/x", true), ("/mnt/my eden/x", false)] {
            let kind = fs(root);
            assert_eq!(kind.as_deref().is_some_and(network), net, "{root}");
        }
        for (fs, net) in [
            ("ext4", false),
            ("xfs", false),
            ("tmpfs", false),
            ("nfs4", true),
            ("cifs", true),
            ("9p", true),
            ("fuse.edenfs", false),
            ("fuse.bindfs", false),
            ("fuseblk", false),
            ("virtiofs", true),
        ] {
            assert_eq!(network(fs), net, "{fs}");
        }
    }

    /// An unreadable mount table, asked about a FUSE tree, is an error that
    /// names the file.
    #[test]
    fn an_unreadable_mount_table_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("none");
        let why = fuse_type(&file, Path::new("/x")).unwrap_err();
        assert!(
            why.starts_with(&format!(
                "cannot read {} to tell the tree's filesystem (",
                file.display()
            )),
            "{why}"
        );
    }

    #[test]
    fn an_answer_is_kept_per_device_and_an_error_is_not() {
        let kinds = Kinds::default();
        let probes = Cell::new(0);
        let probe = |answer: Result<Option<String>, String>| {
            probes.set(probes.get() + 1);
            answer
        };
        assert!(kinds.of(7, || probe(Err("busy".into()))).is_err());
        assert!(kinds.of(7, || probe(Err("busy".into()))).is_err());
        assert_eq!(probes.get(), 2, "an error is asked again");
        assert_eq!(
            kinds.of(7, || probe(Ok(Some("nfs".into())))),
            Ok(Some("nfs".into()))
        );
        assert_eq!(
            kinds.of(7, || probe(Ok(None))),
            Ok(Some("nfs".into())),
            "kept"
        );
        assert_eq!(probes.get(), 3);
        assert_eq!(kinds.of(8, || probe(Ok(None))), Ok(None), "another device");
        assert_eq!(kinds.of(8, || probe(Err("not asked".into()))), Ok(None));
        assert_eq!(probes.get(), 4);
    }

    #[test]
    fn a_tree_on_nfs_is_refused_with_the_reason() {
        let root = Path::new("/src/linux");
        let why = "/src/linux is on nfs4, a network or shared filesystem: watchman does not \
                   see changes made there from other machines";
        assert_eq!(check(Some("nfs4"), root), Err(why.into()));
        assert_eq!(check(Some("fuse.bindfs"), root), Ok(()));
        assert_eq!(check(None, root), Ok(()));
    }

    /// The temporary directory is on a local filesystem, and a path that is
    /// not there is an error that says so.
    #[test]
    fn a_real_directory_is_local_and_a_missing_one_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        assert_eq!(local(&root), Ok(()));
        assert_eq!(local(&root), Ok(()), "kept");
        let missing = root.join("none");
        if cfg!(target_os = "linux") {
            let why = local(&missing).unwrap_err();
            assert!(why.starts_with("cannot tell the filesystem of "), "{why}");
        }
    }
}
