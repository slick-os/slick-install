mod gpt;

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "slick-install", version, about = "Install SlickOS to a disk")]
struct Cli {
    /// Target disk device (e.g. /dev/vda, /dev/sda, /dev/nvme0n1)
    #[arg(long)]
    disk: Option<PathBuf>,

    /// System hostname
    #[arg(long, default_value = "slickos")]
    hostname: String,

    /// Primary username
    #[arg(long, default_value = "slick")]
    username: String,

    /// User password (optional; if omitted, account has no password)
    #[arg(long, default_value = "")]
    password: String,

    /// System timezone (e.g. Europe/Warsaw, UTC)
    #[arg(long, default_value = "Europe/Warsaw")]
    timezone: String,

    /// Keyboard layout (e.g. pl, us, de)
    #[arg(long, default_value = "pl")]
    keymap: String,

    /// Root filesystem (ext4 or btrfs)
    #[arg(long, default_value = "ext4")]
    filesystem: String,

    /// Bootloader (limine, grub, or efistub)
    #[arg(long, default_value = "limine")]
    bootloader: String,

    /// Default desktop theme (dark or light)
    #[arg(long, default_value = "dark")]
    theme: String,

    /// Optional swap partition size in MiB (0 = no swap)
    #[arg(long, default_value = "0")]
    swap_mib: u64,

    /// Manual mode: existing EFI System Partition (skips disk erase)
    #[arg(long)]
    efi_part: Option<PathBuf>,

    /// Manual mode: existing Root Partition (formatted with chosen filesystem)
    #[arg(long)]
    root_part: Option<PathBuf>,

    /// Manual mode: optional existing Swap Partition
    #[arg(long)]
    swap_part: Option<PathBuf>,

    /// Manual mode: keep existing EFI System Partition contents without formatting
    #[arg(long)]
    no_format_efi: bool,

    /// Write GPT partition table only and exit (for Manual Partitioning setup)
    #[arg(long)]
    partition_only: bool,

    /// Custom GPT layout for --partition-only (e.g. efi:512,swap:2048,root:0)
    #[arg(long)]
    layout: Option<String>,

    /// Skip confirmation prompt (WARNING: erases target disk!)
    #[arg(short = 'y', long)]
    yes: bool,

    /// Source rootfs directory (clean squashfs mount in Live ISO)
    #[arg(long, default_value = "/mnt/lower")]
    source: PathBuf,

    /// Live media directory containing boot/vmlinuz, boot/initramfs.cpio.gz, EFI/BOOT/BOOTX64.EFI
    #[arg(long, default_value = "/mnt/media")]
    media: PathBuf,
}

struct DiskInfo {
    path: PathBuf,
    size_bytes: u64,
    model: String,
}

struct MountGuard {
    target: PathBuf,
    boot_mounted: bool,
    root_mounted: bool,
}

impl MountGuard {
    fn new(target: PathBuf) -> Self {
        Self {
            target,
            boot_mounted: false,
            root_mounted: false,
        }
    }

    fn cleanup(&mut self) {
        let _ = Command::new("sync").status();
        if self.boot_mounted {
            let boot = self.target.join("boot");
            let _ = Command::new("umount").arg(&boot).status();
            self.boot_mounted = false;
        }
        if self.root_mounted {
            let _ = Command::new("umount").arg(&self.target).status();
            self.root_mounted = false;
        }
        let _ = fs::remove_dir(&self.target);
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn step(msg: &str) {
    println!("\x1b[1;36m::\x1b[0m \x1b[1m{msg}\x1b[0m");
}

fn sub(msg: &str) {
    println!(" \x1b[1;34m->\x1b[0m {msg}");
}

fn ok(msg: &str) {
    println!(" \x1b[1;32m✓\x1b[0m {msg}");
}

fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to run `{program}`"))?;
    if !status.success() {
        bail!("`{program} {}` exited with {status}", args.join(" "));
    }
    Ok(())
}

fn detect_disks() -> Result<Vec<DiskInfo>> {
    let mut disks = Vec::new();
    for entry in fs::read_dir("/sys/block").context("failed to read /sys/block")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("sr")
            || name.starts_with("zram")
            || name.starts_with("dm-")
        {
            continue;
        }
        let sys_dir = entry.path();
        let sectors: u64 = fs::read_to_string(sys_dir.join("size"))
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let model = fs::read_to_string(sys_dir.join("device/model"))
            .unwrap_or_else(|_| "Block Disk".to_string())
            .trim()
            .to_string();
        disks.push(DiskInfo {
            path: PathBuf::from("/dev").join(&name),
            size_bytes: sectors * 512,
            model,
        });
    }
    disks.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(disks)
}

fn select_disk(cli_disk: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(d) = cli_disk {
        return Ok(d);
    }
    let disks = detect_disks()?;
    if disks.is_empty() {
        bail!("no installable disks found in /sys/block");
    }
    step("Available disks:");
    for (i, d) in disks.iter().enumerate() {
        let gib = d.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        println!("  [{}] {}  ({:.1} GiB)  {}", i + 1, d.path.display(), gib, d.model);
    }
    print!("\x1b[1;36m::\x1b[0m Select disk number [1-{}]: ", disks.len());
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let idx: usize = input
        .trim()
        .parse::<usize>()
        .context("invalid disk selection")?;
    if idx == 0 || idx > disks.len() {
        bail!("selection out of range");
    }
    Ok(disks[idx - 1].path.clone())
}

fn part_path(disk: &Path, num: u32) -> PathBuf {
    let s = disk.to_string_lossy();
    let sep = if s.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        "p"
    } else {
        ""
    };
    PathBuf::from(format!("{s}{sep}{num}"))
}

fn wait_for_partitions_n(disk: &Path, count: u32) -> Result<Vec<PathBuf>> {
    let _ = Command::new("partprobe").arg(disk).status();
    let _ = Command::new("udevadm").arg("settle").status();
    let paths: Vec<PathBuf> = (1..=count).map(|i| part_path(disk, i)).collect();
    for _ in 0..40 {
        if paths.iter().all(|p| p.exists()) {
            return Ok(paths);
        }
        thread::sleep(Duration::from_millis(150));
    }
    bail!(
        "partitions did not appear after partitioning {}",
        disk.display()
    );
}

fn command_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn read_uuid(part: &Path) -> Result<String> {
    let out = Command::new("blkid")
        .arg(part)
        .output()
        .with_context(|| format!("failed to run blkid on {}", part.display()))?;
    if !out.status.success() {
        bail!("blkid failed for {}", part.display());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for token in text.split_whitespace() {
        if let Some(rest) = token.strip_prefix("UUID=") {
            return Ok(rest.trim_matches('"').to_string());
        }
    }
    bail!("UUID not found in blkid output for {}: {text}", part.display());
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    if cli.partition_only {
        let d = cli
            .disk
            .clone()
            .context("--disk is required with --partition-only")?;
        if !d.exists() {
            bail!("disk {} does not exist", d.display());
        }
        if let Some(ref layout_str) = cli.layout {
            let mut specs = Vec::new();
            for item in layout_str.split(',').filter(|s| !s.trim().is_empty()) {
                let (role_s, size_s) = item
                    .split_once(':')
                    .with_context(|| format!("invalid layout entry '{item}', expected role:mib"))?;
                let (role, name) = match role_s.trim() {
                    "efi" => (gpt::PartRole::Efi, "EFI System"),
                    "swap" => (gpt::PartRole::Swap, "Linux Swap"),
                    "root" => (gpt::PartRole::Root, "SlickOS Root"),
                    "data" => (gpt::PartRole::Data, "Linux Data"),
                    other => bail!("unknown partition role '{other}'"),
                };
                let size_mib: u64 = size_s
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid MiB size '{size_s}'"))?;
                specs.push(gpt::GptPartSpec {
                    role,
                    size_mib,
                    name: name.to_string(),
                });
            }
            gpt::write_gpt_custom(&d, &specs)?;
        } else {
            gpt::write_gpt_layout(&d, cli.swap_mib)?;
        }
        let _ = Command::new("blockdev").arg("--rereadpt").arg(&d).status();
        let _ = Command::new("partprobe").arg(&d).status();
        thread::sleep(Duration::from_millis(500));
        return Ok(());
    }

    if !cli.source.is_dir() {
        bail!(
            "clean rootfs source {} not found (run from SlickOS Live ISO or pass --source)",
            cli.source.display()
        );
    }
    if !cli.media.is_dir() {
        bail!(
            "live media directory {} not found (pass --media)",
            cli.media.display()
        );
    }

    let manual_mode = cli.efi_part.is_some() || cli.root_part.is_some();
    let (disk, esp_part, swap_part_opt, root_part) = if manual_mode {
        let ep = cli
            .efi_part
            .clone()
            .context("--efi-part is required in manual partition mode")?;
        let rp = cli
            .root_part
            .clone()
            .context("--root-part is required in manual partition mode")?;
        let d = cli.disk.clone().unwrap_or_else(|| rp.clone());
        step(&format!(
            "Using manual partitions (EFI: {}, Root: {})...",
            ep.display(),
            rp.display()
        ));
        (d, ep, cli.swap_part.clone(), rp)
    } else {
        let d = select_disk(cli.disk)?;
        if !d.exists() {
            bail!("disk {} does not exist", d.display());
        }
        if !cli.yes {
            println!(
                "\n\x1b[1;31mWARNING:\x1b[0m All data on \x1b[1m{}\x1b[0m will be permanently erased!",
                d.display()
            );
            print!("Type 'yes' to continue: ");
            io::stdout().flush()?;
            let mut confirm = String::new();
            io::stdin().read_line(&mut confirm)?;
            if confirm.trim() != "yes" {
                bail!("installation aborted");
            }
        }
        let swap_desc = if cli.swap_mib > 0 {
            format!(" + {} MiB Swap", cli.swap_mib)
        } else {
            String::new()
        };
        step(&format!(
            "Partitioning {} (GPT: 512 MiB EFI{swap_desc} + Root)...",
            d.display()
        ));
        gpt::write_gpt_layout(&d, cli.swap_mib)?;
        let count = if cli.swap_mib > 0 { 3 } else { 2 };
        let parts = wait_for_partitions_n(&d, count)?;
        let (ep, sp, rp) = if cli.swap_mib > 0 {
            (parts[0].clone(), Some(parts[1].clone()), parts[2].clone())
        } else {
            (parts[0].clone(), None, parts[1].clone())
        };
        ok(&format!("partitions ready on {}", d.display()));
        (d, ep, sp, rp)
    };

    let fs_choice = cli.filesystem.trim().to_lowercase();
    let bl_choice = cli.bootloader.trim().to_lowercase();
    if fs_choice != "ext4" && fs_choice != "btrfs" {
        bail!("unsupported filesystem '{}' (use ext4 or btrfs)", cli.filesystem);
    }
    if bl_choice != "limine" && bl_choice != "grub" && bl_choice != "efistub" {
        bail!("unsupported bootloader '{}' (use limine, grub, or efistub)", cli.bootloader);
    }
    if bl_choice == "grub" && !command_exists("grub-install") {
        bail!("grub-install not found on live system (install grub or choose limine)");
    }
    if fs_choice == "btrfs" && !command_exists("mkfs.btrfs") {
        bail!("mkfs.btrfs not found on live system (install btrfs-progs or choose ext4)");
    }

    step("Formatting partitions...");
    if !(manual_mode && cli.no_format_efi) {
        sub(&format!("Formatting {} as FAT32 (EFI)", esp_part.display()));
        run_checked("mkfs.vfat", &["-F", "32", esp_part.to_str().unwrap()])?;
    } else {
        sub(&format!("Keeping existing EFI partition {}", esp_part.display()));
    }

    if let Some(ref sp) = swap_part_opt {
        sub(&format!("Formatting {} as Linux Swap", sp.display()));
        run_checked("mkswap", &[sp.to_str().unwrap()])?;
    }

    let (root_fstype, root_mount_opts) = if fs_choice == "btrfs" {
        sub(&format!("Formatting {} as btrfs (Root)", root_part.display()));
        run_checked("mkfs.btrfs", &["-f", root_part.to_str().unwrap()])?;
        ("btrfs", "defaults,rw,noatime,compress=zstd,subvol=@")
    } else if command_exists("mkfs.ext4") {
        sub(&format!("Formatting {} as ext4 (Root)", root_part.display()));
        run_checked("mkfs.ext4", &["-F", root_part.to_str().unwrap()])?;
        ("ext4", "defaults,rw,noatime")
    } else {
        sub(&format!("Formatting {} as ext2 (Root)", root_part.display()));
        run_checked("mkfs.ext2", &[root_part.to_str().unwrap()])?;
        ("ext2", "defaults,rw,noatime")
    };
    ok("filesystems formatted");

    let target_root = PathBuf::from("/tmp/slick-install-mnt");
    fs::create_dir_all(&target_root)?;
    let mut guard = MountGuard::new(target_root.clone());

    step("Mounting target filesystems...");
    run_checked(
        "mount",
        &["-t", root_fstype, root_part.to_str().unwrap(), target_root.to_str().unwrap()],
    )?;
    guard.root_mounted = true;

    if root_fstype == "btrfs" {
        sub("Creating btrfs subvolumes (@ and @home)...");
        run_checked(
            "btrfs",
            &["subvolume", "create", target_root.join("@").to_str().unwrap()],
        )?;
        run_checked(
            "btrfs",
            &["subvolume", "create", target_root.join("@home").to_str().unwrap()],
        )?;
        run_checked("umount", &[target_root.to_str().unwrap()])?;
        guard.root_mounted = false;
        run_checked(
            "mount",
            &[
                "-t",
                "btrfs",
                "-o",
                "subvol=@,compress=zstd",
                root_part.to_str().unwrap(),
                target_root.to_str().unwrap(),
            ],
        )?;
        guard.root_mounted = true;
        let home_dir = target_root.join("home");
        fs::create_dir_all(&home_dir)?;
        run_checked(
            "mount",
            &[
                "-t",
                "btrfs",
                "-o",
                "subvol=@home,compress=zstd",
                root_part.to_str().unwrap(),
                home_dir.to_str().unwrap(),
            ],
        )?;
    }

    let target_boot = target_root.join("boot");
    fs::create_dir_all(&target_boot)?;
    run_checked(
        "mount",
        &["-t", "vfat", esp_part.to_str().unwrap(), target_boot.to_str().unwrap()],
    )?;
    guard.boot_mounted = true;

    step("Copying SlickOS system files (this may take a moment)...");
    let src_dot = format!("{}/.", cli.source.display());
    run_checked("cp", &["-a", &src_dot, target_root.to_str().unwrap()])?;
    for dir in ["proc", "sys", "dev", "run", "tmp", "mnt", "boot"] {
        fs::create_dir_all(target_root.join(dir))?;
    }
    ok("system files copied");

    step("Configuring system, user account, and bootloader...");
    let root_uuid = read_uuid(&root_part)?;
    let esp_uuid = read_uuid(&esp_part)?;

    let mut fstab = format!(
        "# /etc/fstab - generated by slick-install\n\
         UUID={root_uuid}  /      {root_fstype}  {root_mount_opts}  0  1\n\
         UUID={esp_uuid}   /boot  vfat           defaults,noatime     0  2\n"
    );
    if root_fstype == "btrfs" {
        fstab.push_str(&format!(
            "UUID={root_uuid}  /home  btrfs          defaults,rw,noatime,compress=zstd,subvol=@home  0  2\n"
        ));
    }
    if let Some(ref sp) = swap_part_opt {
        if let Ok(sw_uuid) = read_uuid(sp) {
            fstab.push_str(&format!(
                "UUID={sw_uuid}   none   swap           sw                   0  0\n"
            ));
        }
    }
    fs::write(target_root.join("etc/fstab"), fstab)?;
    fs::write(target_root.join("etc/hostname"), format!("{}\n", cli.hostname))?;

    // Persistent machine-id for systemd
    let _ = fs::remove_file(target_root.join("etc/machine-id"));
    let _ = Command::new("chroot")
        .args([
            target_root.to_str().unwrap(),
            "/usr/bin/systemd-machine-id-setup",
        ])
        .status();

    // Timezone
    let tz_rel = format!("usr/share/zoneinfo/{}", cli.timezone.trim());
    if target_root.join(&tz_rel).exists() {
        let localtime = target_root.join("etc/localtime");
        let _ = fs::remove_file(&localtime);
        let _ = std::os::unix::fs::symlink(format!("/{tz_rel}"), &localtime);
    }

    // Keyboard layout (Wayfire + vconsole)
    let keymap = cli.keymap.trim();
    if !keymap.is_empty() {
        let _ = fs::write(
            target_root.join("etc/vconsole.conf"),
            format!("KEYMAP={keymap}\n"),
        );
        let wf_path = target_root.join("etc/xdg/wayfire/wayfire.ini");
        if let Ok(wf) = fs::read_to_string(&wf_path) {
            let updated: Vec<String> = wf
                .lines()
                .map(|line| {
                    if line.trim_start().starts_with("xkb_layout") {
                        format!("xkb_layout = {keymap}")
                    } else {
                        line.to_string()
                    }
                })
                .collect();
            let _ = fs::write(&wf_path, updated.join("\n") + "\n");
        }
    }

    // User account setup
    let username = cli.username.trim();
    let final_user = if username.is_empty() { "slick" } else { username };
    if final_user != "slick" {
        if let Ok(passwd_txt) = fs::read_to_string(target_root.join("etc/passwd")) {
            let updated = passwd_txt.replace(
                "slick:x:1000:1000:SlickOS User:/home/slick:/bin/sh",
                &format!("{final_user}:x:1000:1000:{final_user}:/home/{final_user}:/bin/sh"),
            );
            let _ = fs::write(target_root.join("etc/passwd"), updated);
        }
        if let Ok(group_txt) = fs::read_to_string(target_root.join("etc/group")) {
            let updated = group_txt.replace("slick", final_user);
            let _ = fs::write(target_root.join("etc/group"), updated);
        }
        if let Ok(shadow_txt) = fs::read_to_string(target_root.join("etc/shadow")) {
            let updated = shadow_txt.replace("slick:", &format!("{final_user}:"));
            let _ = fs::write(target_root.join("etc/shadow"), updated);
        }
        let old_home = target_root.join("home/slick");
        let new_home = target_root.join("home").join(final_user);
        if old_home.exists() && !new_home.exists() {
            let _ = fs::rename(&old_home, &new_home);
        } else {
            let _ = fs::create_dir_all(&new_home);
        }
        if let Ok(doas_txt) = fs::read_to_string(target_root.join("etc/doas.conf")) {
            let updated = doas_txt.replace("slick", final_user);
            let _ = fs::write(target_root.join("etc/doas.conf"), updated);
        }
        let autologin_path = target_root.join("etc/systemd/system/getty@tty1.service.d/autologin.conf");
        if let Ok(al_txt) = fs::read_to_string(&autologin_path) {
            let updated = al_txt.replace("--autologin slick", &format!("--autologin {final_user}"));
            let _ = fs::write(&autologin_path, updated);
        }
    }

    if !cli.password.is_empty() {
        sub(&format!("Setting password for {final_user}..."));
        let mut child = Command::new("chroot")
            .args([target_root.to_str().unwrap(), "/usr/bin/passwd", final_user])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("failed to run chroot passwd")?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "{}", cli.password);
            let _ = writeln!(stdin, "{}", cli.password);
        }
        let status = child.wait()?;
        if !status.success() {
            sub("warning: passwd exited with non-zero status");
        }
    }

    // Default theme preference
    let theme_val = if cli.theme.trim().eq_ignore_ascii_case("light") {
        "light"
    } else {
        "dark"
    };
    let user_cfg_dir = target_root.join("home").join(final_user).join(".config/slickos");
    let _ = fs::create_dir_all(&user_cfg_dir);
    let _ = fs::write(user_cfg_dir.join("theme"), format!("{theme_val}\n"));
    let foot_cfg_dir = target_root.join("home").join(final_user).join(".config/foot");
    let _ = fs::create_dir_all(&foot_cfg_dir);
    let _ = fs::write(
        foot_cfg_dir.join("theme.ini"),
        format!("[main]\ninitial-color-theme={theme_val}\n"),
    );
    let user_home = target_root.join("home").join(final_user);
    let _ = Command::new("chown")
        .args(["-R", "1000:1000", &user_home.to_string_lossy()])
        .status();

    let kernel_dir = target_boot.join("boot");
    fs::create_dir_all(&kernel_dir)?;
    fs::copy(
        cli.media.join("boot/vmlinuz"),
        kernel_dir.join("vmlinuz"),
    )
    .context("failed to copy vmlinuz from live media")?;
    fs::copy(
        cli.media.join("boot/initramfs.cpio.gz"),
        kernel_dir.join("initramfs.cpio.gz"),
    )
    .context("failed to copy initramfs.cpio.gz from live media")?;

    let root_extra_flags = if root_fstype == "btrfs" {
        " rootfstype=btrfs rootflags=subvol=@"
    } else {
        " rootfstype=ext4"
    };
    if bl_choice == "grub" {
        sub("Installing GRUB (UEFI) bootloader...");
        let grub_boot_dir = target_boot.join("boot");
        let grub_cfg_dir = grub_boot_dir.join("grub");
        fs::create_dir_all(&grub_cfg_dir)?;
        let status = Command::new("grub-install")
            .args([
                "--target=x86_64-efi",
                &format!("--efi-directory={}", target_boot.display()),
                &format!("--boot-directory={}", grub_boot_dir.display()),
                "--bootloader-id=SlickOS",
                "--removable",
                "--recheck",
            ])
            .status()
            .context("failed to run grub-install")?;
        if !status.success() {
            bail!("grub-install failed with status {status}");
        }
        let grub_cfg = format!(
            "set timeout=3\n\
             set default=0\n\n\
             menuentry \"SlickOS\" {{\n\
                 search --no-floppy --fs-uuid --set=root {esp_uuid}\n\
                 linux /boot/vmlinuz root=UUID={root_uuid}{root_extra_flags} rw console=ttyS0 console=tty0 quiet loglevel=3\n\
                 initrd /boot/initramfs.cpio.gz\n\
             }}\n"
        );
        fs::write(grub_cfg_dir.join("grub.cfg"), grub_cfg)?;
    } else if bl_choice == "efistub" {
        sub("Configuring UEFI EFISTUB boot entry...");
        let efi_slick_dir = target_boot.join("EFI/SlickOS");
        fs::create_dir_all(&efi_slick_dir)?;
        fs::copy(
            cli.media.join("boot/vmlinuz"),
            efi_slick_dir.join("vmlinuz.efi"),
        )?;
        fs::copy(
            cli.media.join("boot/initramfs.cpio.gz"),
            efi_slick_dir.join("initramfs.cpio.gz"),
        )?;
        if command_exists("efibootmgr") {
            let disk_str = disk.to_string_lossy().to_string();
            let cmdline = format!(
                "root=UUID={root_uuid}{root_extra_flags} rw initrd=\\EFI\\SlickOS\\initramfs.cpio.gz console=ttyS0 console=tty0 quiet loglevel=3"
            );
            let _ = Command::new("efibootmgr")
                .args([
                    "--create",
                    "--disk",
                    &disk_str,
                    "--part",
                    "1",
                    "--label",
                    "SlickOS",
                    "--loader",
                    "\\EFI\\SlickOS\\vmlinuz.efi",
                    "--unicode",
                    &cmdline,
                ])
                .status();
        } else {
            sub("efibootmgr not present; installing fallback EFI/BOOT/BOOTX64.EFI");
            let efi_boot_dir = target_boot.join("EFI/BOOT");
            fs::create_dir_all(&efi_boot_dir)?;
            fs::copy(
                cli.media.join("boot/vmlinuz"),
                efi_boot_dir.join("BOOTX64.EFI"),
            )?;
        }
    } else {
        sub("Installing Limine bootloader...");
        let efi_boot_dir = target_boot.join("EFI/BOOT");
        let limine_dir = target_boot.join("boot/limine");
        fs::create_dir_all(&efi_boot_dir)?;
        fs::create_dir_all(&limine_dir)?;

        fs::copy(
            cli.media.join("EFI/BOOT/BOOTX64.EFI"),
            efi_boot_dir.join("BOOTX64.EFI"),
        )
        .context("failed to copy BOOTX64.EFI from live media")?;

        let limine_conf = format!(
            "timeout: 3\n\n\
             /SlickOS\n\
                 protocol: linux\n\
                 path: boot():/boot/vmlinuz\n\
                 module_path: boot():/boot/initramfs.cpio.gz\n\
                 cmdline: root=UUID={root_uuid}{root_extra_flags} rw console=ttyS0 console=tty0 quiet loglevel=3\n"
        );
        fs::write(target_boot.join("limine.conf"), &limine_conf)?;
        fs::write(limine_dir.join("limine.conf"), &limine_conf)?;
    }
    ok("bootloader and system configuration written");

    step("Syncing and unmounting...");
    guard.cleanup();
    ok(&format!(
        "SlickOS installed on {}! You can now reboot and remove the ISO.",
        disk.display()
    ));
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("\x1b[1;31merror:\x1b[0m {err:#}");
        std::process::exit(1);
    }
}
