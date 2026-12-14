use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use gtk::gio::SubprocessFlags;
use libc::SIGINT;

use crate::config::{self, get_data_dir, vm_dir, GIB};

// static FD numbers
// stdio uses 0, 1, 2; start at 3
const GPU_VHOST_FD: i32 = 3;
const NET_VHOST_FD: i32 = 4;
const KVM_FD: i32 = 5;
const DISK_FD: i32 = 6;
const INITRD_FD: i32 = 7;
const KERNEL_FD: i32 = 8;
const AGENT_DISK_FD: i32 = 9;
const CONSOLE_VHOST_FD: i32 = 10;
const AGENT_PORT_FD: i32 = 11;

// Mirror relevant flatpak-spawn's sandbox flag numbers
// Newer flatpak portal versions support non-magic-number flags
// TODO: Once newer flatpak versions can be expected to run everywhere (-> is in Debian Stable), re-apply b96b5d8
// OR: Refactor to use call DBUS interface directly
const SANDBOX_DISPLAY: u32 = 1;
const SANDBOX_GPU: u32 = 4;

enum SandboxNet { Denied, Shared }

fn vhost_user_pair() -> (OwnedFd, OwnedFd) {
    let (backend, frontend) = UnixStream::pair().expect("socketpair for the vhost-user link");
    (backend.into(), frontend.into())
}

// Call process using "flatpak-spawn --sandbox" and given permissions
fn spawn_sandboxed(
    flags: &[u32],
    net: SandboxNet,
    fds: Vec<(OwnedFd, i32)>,
    args: &[&OsStr],
) -> gtk::gio::Subprocess {
    let mut argv: Vec<OsString> = vec![
        "flatpak-spawn".into(),
        "--sandbox".into(),
        "--watch-bus".into(),
        "--directory=/".into(),
    ];
    argv.extend(fds.iter().map(|(_, target)| OsString::from(format!("--forward-fd={}", target))));
    if let SandboxNet::Denied = net {
        argv.push("--no-network".into());
    }
    argv.extend(flags.iter().map(|f| OsString::from(format!("--sandbox-flag={}", f))));
    argv.extend(args.iter().map(|a| (*a).to_owned()));

    let launcher = gtk::gio::SubprocessLauncher::new(SubprocessFlags::empty());
    for (fd, target) in fds {
        // SAFETY: take_fd() uses BorrowedFd only to transport an int to C
        launcher.take_fd(fd, unsafe { BorrowedFd::borrow_raw(target) });
    }
    let argv_ref: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    launcher.spawn(&argv_ref).expect("start of sandboxed process")
}

fn open_fd(path: &Path, write: bool) -> OwnedFd {
    OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)
        .unwrap_or_else(|e| panic!("opening {}: {}", path.display(), e))
        .into()
}

fn wayland_sock_path() -> PathBuf {
    let runtime_dir = env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let display = env::var("WAYLAND_DISPLAY").expect("WAYLAND_DISPLAY");
    PathBuf::from(runtime_dir).join(display)
}

// The agent is passed as a tar on a read-only disk; the unpacking and running
// is configured via SMBIOS and kernel parameters
const AGENT_PAYLOAD_PATH: &str = "/app/share/bubbles/agent.tar";
// Pinned clear of the slots crosvm assigns itself (00:01.0 to 00:08.0)
// Avoid populating lower ends in order to prevent conflict with passt's hardcoded address
const AGENT_DISK_PCI_ADDRESS: &str = "00:10.0";

// /run is noexec in the guest, hence a tmpfs of its own to unpack into.
const AGENT_MOUNT_UNIT: &str = r"[Unit]
ConditionPathExists=!/etc/initrd-release
[Mount]
What=tmpfs
Where=/run/bubbles
Type=tmpfs
Options=mode=0755,nosuid,nodev
";

// Runs on the guest's glibc, built against the runtime's.
const AGENT_SERVICE_UNIT: &str = r"[Unit]
Description=Bubbles agent
ConditionPathExists=!/etc/initrd-release
RequiresMountsFor=/run/bubbles
BindsTo=dev-disk-by\x2did-virtio\x2dbubbles\x2dagent.device
After=dev-disk-by\x2did-virtio\x2dbubbles\x2dagent.device
BindsTo=dev-virtio\x2dports-bubbles\x2dagent.device
After=dev-virtio\x2dports-bubbles\x2dagent.device
RefuseManualStart=yes
RefuseManualStop=yes
[Service]
User=user
ExecStartPre=+/bin/sh -c 'tar -xf /dev/disk/by-id/virtio-bubbles-agent -C /run/bubbles'
ExecStartPre=+/bin/chown user /dev/virtio-ports/bubbles-agent
ExecStart=/run/bubbles/bubbles-agent
WorkingDirectory=~
Environment=XDG_RUNTIME_DIR=/run/user/1000
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
EnvironmentFile=/run/environment.d/bubbles.conf
";

const LOCK_PASSWORD_UNIT: &str = r#"[Unit]
ConditionPathExists=!/etc/initrd-release
Before=systemd-user-sessions.service
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'if passwd -S user | grep -q "^user NP "; then usermod -p "!" user; fi'
"#;

// %H is the bubble name, set via systemd.hostname; see exports::desktop_entry.
const TMPFILES_EXTRA: &str = "\
f /etc/sudoers.d/bubbles 0440 root root - user ALL=(ALL) NOPASSWD: ALL\\n
d /run/systemd/user 0755 root root -
d /run/systemd/user/sommelier.service.d 0755 root root -
f+ /run/systemd/user/sommelier.service.d/bubbles.conf 0644 root root - [Service]\\nEnvironment=SOMMELIER_VM_IDENTIFIER=%H\\n
d /run/environment.d 0755 root root -
f+ /run/environment.d/bubbles.conf 0644 root root - PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/home/user/.nix-profile/bin\\nXDG_DATA_DIRS=/home/user/.nix-profile/share:/home/user/.local/share/flatpak/exports/share:/var/lib/flatpak/exports/share:/usr/local/share:/usr/share\\nWAYLAND_DISPLAY=wayland-0\\nXDG_SESSION_TYPE=wayland\\nELECTRON_OZONE_PLATFORM_HINT=auto\\n
";

// Single-quoted, crosvm's key=value parser takes the base64 and the '=' and ':'
// around it literally.
fn credential_oem_string(name: &str, content: &str) -> String {
    format!("'io.systemd.credential.binary:{}={}'", name, gtk::glib::base64_encode(content.as_bytes()))
}

pub async fn create_vm(name: String) {
    let vm_dir_path = vm_dir(&name);
    tokio::fs::create_dir_all(&vm_dir_path).await.expect("directories to be created");
    let image_base_path = get_data_dir().join("images/debian-13");
    let image_disk_path = image_base_path.join("disk.img");
    let image_linuz_path = image_base_path.join("vmlinuz");
    let image_initrd_path = image_base_path.join("initrd.img");
    println!("copy disk.img...");
    tokio::fs::copy(image_disk_path, vm_dir_path.join("disk.img")).await.expect("disk copy to succeed");
    println!("copy vmlinuz...");
    tokio::fs::copy(image_linuz_path, vm_dir_path.join("vmlinuz")).await.expect("vmlinuz copy to succeed");
    println!("copy initrd.img...");
    tokio::fs::copy(image_initrd_path, vm_dir_path.join("initrd.img")).await.expect("initrd copy to succeed");

    println!("resize disk.img...");
    let f = tokio::fs::OpenOptions::new().write(true).open(vm_dir_path.join("disk.img")).await
        .expect("open image");
    let current_size = f.metadata().await.expect("stat image").len();
    f.set_len(current_size + 15 * GIB).await.expect("resize image");

    println!("save config...");
    config::save_config(&name, &config::BubbleConfig::default());
    println!("done copy");
}

#[derive(Debug, Clone)]
pub struct SpawnedVm {
    pub crosvm_process: gtk::gio::Subprocess,
    pub passt_process: gtk::gio::Subprocess,
    pub gpu_process: gtk::gio::Subprocess,
    pub console_process: gtk::gio::Subprocess,
}

impl SpawnedVm {
    pub fn force_stop(&self) {
        self.crosvm_process.send_signal(SIGINT); // Marker: Incompatible with Windows
        self.passt_process.send_signal(SIGINT);
        self.gpu_process.send_signal(SIGINT);
        self.console_process.send_signal(SIGINT);
    }
}

pub fn spawn_vm(vm_name: &str) -> (SpawnedVm, UnixStream) {
    let image_base_path = vm_dir(vm_name);
    let config = config::load_config(vm_name);
    let image_disk_path = image_base_path.join("disk.img");
    let image_linuz_path = image_base_path.join("vmlinuz");
    let image_initrd_path = image_base_path.join("initrd.img");

    let (net_backend_fd, net_frontend_fd) = vhost_user_pair();
    let net_fd_arg = format!("{}", NET_VHOST_FD);
    let mut passt_args: Vec<&OsStr> = vec![
        OsStr::new("/app/bin/passt"),
        OsStr::new("-f"),
        OsStr::new("--vhost-user"),
        OsStr::new("--fd"),
        OsStr::new(&net_fd_arg),
    ];
    let user_forwards = format!("127.0.0.1/{}", config.tcp_ports.join(","));
    if !config.tcp_ports.is_empty() {
        passt_args.push(OsStr::new("--tcp-ports"));
        passt_args.push(OsStr::new(&user_forwards));
    }
    passt_args.push(OsStr::new("--map-host-loopback"));
    if config.map_host_loopback {
        passt_args.push(OsStr::new("169.254.0.1"));
    } else {
        passt_args.push(OsStr::new("none"));
    }
    passt_args.push(OsStr::new("--dns-forward"));
    passt_args.push(OsStr::new("169.254.0.1"));
    let passt_process = spawn_sandboxed(
        &[],
        SandboxNet::Shared,
        vec![(net_backend_fd, NET_VHOST_FD)],
        &passt_args,
    );

    let wayland_sock = wayland_sock_path();

    let (gpu_backend_fd, gpu_frontend_fd) = vhost_user_pair();
    let gpu_fd_arg = format!("--fd={}", GPU_VHOST_FD);
    let gpu_process = spawn_sandboxed(
        &[SANDBOX_DISPLAY, SANDBOX_GPU],
        SandboxNet::Denied,
        vec![(gpu_backend_fd, GPU_VHOST_FD)],
        &[
            OsStr::new("/app/bin/crosvm"),
            OsStr::new("device"),
            OsStr::new("gpu"),
            OsStr::new(&gpu_fd_arg),
            OsStr::new("--wayland-sock"),
            wayland_sock.as_os_str(),
            OsStr::new("--params"),
            OsStr::new(r#"{"context-types":"cross-domain","displays":[]}"#),
        ],
    );

    let (agent_port, agent_port_fd) = UnixStream::pair()
        .expect("socketpair for the agent port");
    let (console_backend_fd, console_frontend_fd) = vhost_user_pair();
    let console_fd_arg = format!("--fd={}", CONSOLE_VHOST_FD);
    let agent_port_str = format!(
        "type=file,name=bubbles-agent,path=/proc/self/fd/{0},input=/proc/self/fd/{0}",
        AGENT_PORT_FD,
    );
    let console_process = spawn_sandboxed(
        &[],
        SandboxNet::Denied,
        vec![
            (console_backend_fd, CONSOLE_VHOST_FD),
            (agent_port_fd.into(), AGENT_PORT_FD),
        ],
        &[
            OsStr::new("/app/bin/crosvm"),
            OsStr::new("device"),
            OsStr::new("console"),
            OsStr::new(&console_fd_arg),
            OsStr::new("--port"),
            OsStr::new(&agent_port_str),
        ],
    );

    let kvm_fd = open_fd(Path::new("/dev/kvm"), true);
    let disk_fd = open_fd(&image_disk_path, true);
    let initrd_fd = open_fd(&image_initrd_path, false);
    let kernel_fd = open_fd(&image_linuz_path, false);
    let agent_disk_fd = open_fd(Path::new(AGENT_PAYLOAD_PATH), false);

    // Pinning pci address to match image's enp0s7
    let passt_socket_str = format!("net,socket=/proc/self/fd/{},pci-address=00:07.0", NET_VHOST_FD);
    let gpu_socket_str = format!("gpu,socket=/proc/self/fd/{}", GPU_VHOST_FD);
    let console_socket_str = format!("console,socket=/proc/self/fd/{}", CONSOLE_VHOST_FD);
    let hypervisor_str = format!("kvm[device=/proc/self/fd/{}]", KVM_FD);
    let disk_str = format!("/proc/self/fd/{}", DISK_FD);
    let initrd_str = format!("/proc/self/fd/{}", INITRD_FD);
    let kernel_str = format!("/proc/self/fd/{}", KERNEL_FD);
    let cpus_str = format!("num-cores={}", config.cpus);
    let ram_str = format!("{}", config.ram_mb);
    let hostname_param = format!("systemd.hostname={}", vm_name);
    let agent_disk_str = format!(
        "/proc/self/fd/{},ro=true,id=bubbles-agent,pci-address={}",
        AGENT_DISK_FD, AGENT_DISK_PCI_ADDRESS,
    );
    let smbios_str = format!(
        "oem-strings=[{},{},{},{}]",
        credential_oem_string("systemd.extra-unit.run-bubbles.mount", AGENT_MOUNT_UNIT),
        credential_oem_string("systemd.extra-unit.bubbles-agent.service", AGENT_SERVICE_UNIT),
        credential_oem_string("systemd.extra-unit.bubbles-lock-password.service", LOCK_PASSWORD_UNIT),
        credential_oem_string("tmpfiles.extra", TMPFILES_EXTRA),
    );
    let crosvm_args: Vec<&OsStr> = vec![
        OsStr::new("/app/bin/crosvm"),
        OsStr::new("run"),
        OsStr::new("--name"),
        OsStr::new(vm_name),
        OsStr::new("--cpus"),
        OsStr::new(&cpus_str),
        OsStr::new("-m"),
        OsStr::new(&ram_str),
        OsStr::new("--hypervisor"),
        OsStr::new(&hypervisor_str),
        OsStr::new("--rwdisk"),
        OsStr::new(&disk_str),
        OsStr::new("--block"),
        OsStr::new(&agent_disk_str),
        OsStr::new("--smbios"),
        OsStr::new(&smbios_str),
        OsStr::new("--initrd"),
        OsStr::new(&initrd_str),
        // Sandboxing implemented using flatpak sandboxing instead
        OsStr::new("--disable-sandbox"),
        OsStr::new("--vhost-user"),
        OsStr::new(&gpu_socket_str),
        OsStr::new("--vhost-user"),
        OsStr::new(&passt_socket_str),
        OsStr::new("--vhost-user"),
        OsStr::new(&console_socket_str),
        OsStr::new("--serial"),
        OsStr::new("type=stdout,hardware=serial,num=1,console,stdin"),
        OsStr::new("-p"),
        OsStr::new("root=/dev/vda2"),
        OsStr::new("-p"),
        OsStr::new(&hostname_param),
        OsStr::new("-p"),
        OsStr::new("systemd.wants=bubbles-agent.service"),
        OsStr::new("-p"),
        OsStr::new("systemd.wants=bubbles-lock-password.service"),
        // The image's own agent and its proxies, for this boot only:
        // started by an older app, the bubble still gets them.
        OsStr::new("-p"),
        OsStr::new("systemd.mask=bubbles.service"),
        OsStr::new("-p"),
        OsStr::new("systemd.mask=bubbles-proxy.service"),
        OsStr::new("-p"),
        OsStr::new("systemd.mask=bubbles-proxy-2.service"),
        OsStr::new(&kernel_str),
    ];
    let crosvm_process = spawn_sandboxed(
        &[],
        SandboxNet::Denied,
        vec![
            (gpu_frontend_fd, GPU_VHOST_FD),
            (net_frontend_fd, NET_VHOST_FD),
            (kvm_fd, KVM_FD),
            (disk_fd, DISK_FD),
            (initrd_fd, INITRD_FD),
            (kernel_fd, KERNEL_FD),
            (agent_disk_fd, AGENT_DISK_FD),
            (console_frontend_fd, CONSOLE_VHOST_FD),
        ],
        &crosvm_args,
    );
    let vm = SpawnedVm {
        crosvm_process,
        passt_process,
        gpu_process,
        console_process,
    };
    (vm, agent_port)
}
