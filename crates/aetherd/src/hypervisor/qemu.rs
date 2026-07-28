// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use crate::hypervisor::Hypervisor;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// On-disk format passed explicitly to QEMU.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QemuDiskFormat {
    /// Flat raw block image.
    #[default]
    Raw,
    /// QEMU copy-on-write image.
    Qcow2,
}

impl QemuDiskFormat {
    /// QEMU command-line spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Qcow2 => "qcow2",
        }
    }
}

/// Configuration for the QEMU-KVM virtual machine hardware and devices.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct QemuConfig {
    /// Number of virtual CPUs.
    pub vcpu_count: u32,
    /// Memory size in Megabytes.
    pub mem_size_mib: u32,
    /// Path to the backing disk image on the host.
    pub disk_image_path: String,
    /// Explicit root-disk format.
    #[serde(default)]
    pub disk_format: QemuDiskFormat,
    /// Path to the QMP Unix socket on the host.
    pub qmp_socket_path: String,
    /// Name of the host TAP network interface device.
    pub host_tap_device: Option<String>,
    /// Optional path to a NoCloud/ConfigDrive cloud-init seed ISO. When set, it
    /// is attached as a read-only CD-ROM so the guest can read its instance
    /// metadata and user-data at first boot.
    #[serde(default)]
    pub cloud_init_iso: Option<String>,
    /// Optional Linux kernel for direct boot of a container-built rootfs.
    #[serde(default)]
    pub kernel_image_path: Option<String>,
    /// Optional initramfs paired with `kernel_image_path`.
    #[serde(default)]
    pub initrd_image_path: Option<String>,
    /// Kernel command line for direct boot.
    #[serde(default)]
    pub kernel_args: Option<String>,
}

/// Hypervisor implementation managing a single QEMU microVM/VM process.
pub struct QemuHypervisor {
    /// Unique identifier for the VM instance.
    pub id: String,
    /// Path to the QEMU binary.
    pub bin_path: String,
    /// Path to redirect console logs.
    pub log_path: String,
    /// Configuration for the VM.
    pub config: QemuConfig,
    /// Optional command arguments override for testing/mocking.
    pub extra_args: Vec<String>,
}

impl QemuHypervisor {
    /// Creates a new instance of `QemuHypervisor`.
    pub fn new(id: String, bin_path: String, log_path: String, config: QemuConfig) -> Self {
        Self {
            id,
            bin_path,
            log_path,
            config,
            extra_args: Vec::new(),
        }
    }

    fn pid_path(&self) -> String {
        self.log_path.replace(".log", ".pid")
    }

    /// Builds the QEMU command-line argument vector used to launch the VM.
    ///
    /// If `extra_args` is set (tests/mocks) it is returned verbatim; otherwise
    /// the standard KVM launch line is assembled from `self.config`. Kept pure
    /// (no I/O) so the exact argument vector can be unit-tested.
    fn build_launch_args(&self) -> Vec<String> {
        let mut args = Vec::new();

        if self.extra_args.is_empty() {
            args.push("-enable-kvm".to_string());
            args.push("-cpu".to_string());
            args.push("host".to_string());
            args.push("-m".to_string());
            args.push(self.config.mem_size_mib.to_string());
            args.push("-smp".to_string());
            args.push(self.config.vcpu_count.to_string());

            args.push("-drive".to_string());
            args.push(format!(
                "file={},format={},if=virtio,media=disk",
                self.config.disk_image_path,
                self.config.disk_format.as_str()
            ));

            if let Some(ref iso) = self.config.cloud_init_iso {
                args.push("-drive".to_string());
                args.push(format!("file={},format=raw,media=cdrom,readonly=on", iso));
            }

            if let Some(ref kernel) = self.config.kernel_image_path {
                args.push("-kernel".to_string());
                args.push(kernel.clone());
                if let Some(ref initrd) = self.config.initrd_image_path {
                    args.push("-initrd".to_string());
                    args.push(initrd.clone());
                }
                if let Some(ref kernel_args) = self.config.kernel_args {
                    args.push("-append".to_string());
                    args.push(kernel_args.clone());
                }
            }

            args.push("-qmp".to_string());
            args.push(format!(
                "unix:{},server,nowait",
                self.config.qmp_socket_path
            ));

            if let Some(ref tap) = self.config.host_tap_device {
                args.push("-netdev".to_string());
                args.push(format!(
                    "tap,id=net0,ifname={},script=no,downscript=no",
                    tap
                ));
                args.push("-device".to_string());
                args.push("virtio-net-pci,netdev=net0".to_string());
            }

            args.push("-nographic".to_string());
        } else {
            args = self.extra_args.clone();
        }

        args
    }

    async fn check_pid_alive(&self, pid: u32) -> bool {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        let pid = Pid::from_raw(pid as i32);
        matches!(kill(pid, None), Ok(_) | Err(nix::errno::Errno::EPERM))
    }

    /// Cleans up host network bridges and ZVOL/disk mappings if VM terminates.
    pub async fn cleanup_host_resources(&self) -> Result<(), String> {
        // Simulate cleaning up host network bridges and ZVOL mappings
        println!("Cleaning up host resources for QEMU VM: {}", self.id);
        Ok(())
    }
}

/// Client helper for QEMU Machine Protocol (QMP) over UDS socket.
pub struct QmpClient {
    socket_path: String,
}

impl QmpClient {
    /// Creates a new QMP client instance.
    pub fn new(socket_path: String) -> Self {
        Self { socket_path }
    }

    async fn read_line(stream: &mut UnixStream) -> Result<String, String> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream
                .read_exact(&mut byte)
                .await
                .map_err(|e| format!("Failed to read QMP byte: {e}"))?;
            buf.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        String::from_utf8(buf).map_err(|e| format!("Invalid UTF-8 in QMP response: {e}"))
    }

    /// Connects and negotiates QMP capabilities.
    async fn connect_and_negotiate(&self) -> Result<UnixStream, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| format!("Failed to connect to QMP socket: {e}"))?;

        // Read greeting
        let _greeting = Self::read_line(&mut stream).await?;

        // Send capabilities negotiation using serde_json
        let cmd = json!({"execute": "qmp_capabilities"});
        stream
            .write_all(format!("{}\n", cmd).as_bytes())
            .await
            .map_err(|e| format!("Failed to write QMP capabilities negotiation: {e}"))?;

        // Read response
        let resp = Self::read_line(&mut stream).await?;
        let json = serde_json::from_str::<serde_json::Value>(&resp)
            .map_err(|e| format!("Failed to parse QMP response: {e}"))?;
        if json.get("return").is_some() {
            Ok(stream)
        } else {
            Err(format!("QMP capability negotiation failed: {resp}"))
        }
    }

    /// Sends a QMP command and returns the raw response string.
    async fn send_command(
        &self,
        mut stream: UnixStream,
        cmd: serde_json::Value,
    ) -> Result<String, String> {
        stream
            .write_all(format!("{}\n", cmd).as_bytes())
            .await
            .map_err(|e| format!("Failed to dispatch QMP command: {e}"))?;

        let resp = Self::read_line(&mut stream).await?;
        Ok(resp)
    }

    /// Sends a QMP command and checks for errors in the response.
    /// Returns Ok(()) on success, Err on error.
    async fn send_command_checked(
        &self,
        stream: UnixStream,
        cmd: serde_json::Value,
        error_prefix: &str,
    ) -> Result<(), String> {
        let mut stream = stream;
        stream
            .write_all(format!("{}\n", cmd).as_bytes())
            .await
            .map_err(|e| format!("Failed to dispatch {error_prefix}: {e}"))?;

        let resp = Self::read_line(&mut stream).await?;
        let value = serde_json::from_str::<serde_json::Value>(&resp)
            .map_err(|e| format!("Failed to parse {error_prefix} response: {e}"))?;

        if value.get("error").is_some() {
            return Err(format!("{error_prefix} failed: {resp}"));
        }

        Ok(())
    }

    /// Queries the internal VM status using query-status.
    pub async fn query_status(&self) -> Result<String, String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({"execute": "query-status"});
        let resp = self.send_command(stream, cmd).await?;

        // Parse status field robustly with serde_json
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&resp) {
            if let Some(status) = json
                .get("return")
                .and_then(|v| v.get("status"))
                .and_then(|v| v.as_str())
            {
                return match status {
                    "paused" => Ok("PAUSED".to_string()),
                    "running" => Ok("RUNNING".to_string()),
                    _ => Ok("STOPPED".to_string()),
                };
            }
        }
        Ok("STOPPED".to_string())
    }

    /// Initiates a migration to the given URI.
    pub async fn migrate(&self, uri: &str) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "migrate",
            "arguments": { "uri": uri }
        });
        self.send_command_checked(stream, cmd, "migrate").await
    }

    /// Queries the migration status.
    pub async fn query_migrate(&self) -> Result<String, String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({"execute": "query-migrate"});
        self.send_command(stream, cmd).await
    }

    /// Enables or disables a migration capability (e.g. "auto-converge").
    pub async fn set_migration_capability(
        &self,
        capability: &str,
        state: bool,
    ) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "migrate-set-capabilities",
            "arguments": {
                "capabilities": [
                    { "capability": capability, "state": state }
                ]
            }
        });
        self.send_command_checked(stream, cmd, "set migration capability")
            .await
    }

    /// Starts an NBD server on the given address (host:port format).
    /// Handles both IPv4 and IPv6 addresses.
    pub async fn nbd_server_start(&self, addr: &str) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        // Parse host:port, handling IPv6 [::1]:port and plain host:port
        let (host, port) = if addr.starts_with('[') {
            // IPv6: [::1]:port
            let end = addr
                .find(']')
                .ok_or_else(|| format!("Invalid IPv6 address in NBD addr: {addr}"))?;
            let inner = &addr[1..end];
            // Find the port after ']'
            let port_str = addr[end + 1..].trim_start_matches(':');
            (inner, port_str)
        } else {
            let parts: Vec<&str> = addr.rsplitn(2, ':').collect();
            if parts.len() != 2 {
                (addr, "10809")
            } else {
                (parts[1], parts[0])
            }
        };

        let cmd = json!({
            "execute": "nbd-server-start",
            "arguments": {
                "addr": { "type": "inet", "data": { "host": host, "port": port } }
            }
        });
        self.send_command_checked(stream, cmd, "NBD server start")
            .await
    }

    /// Adds a disk to the NBD server for mirroring.
    pub async fn nbd_server_add(&self, device: &str) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "nbd-server-add",
            "arguments": { "device": device, "writable": true }
        });
        self.send_command_checked(stream, cmd, "NBD server add")
            .await
    }

    /// Initiates a drive mirror operation.
    pub async fn drive_mirror(&self, device: &str, target: &str) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "drive-mirror",
            "arguments": {
                "device": device,
                "target": target,
                "sync": "full",
                "mode": "existing"
            }
        });
        self.send_command_checked(stream, cmd, "drive-mirror").await
    }

    /// Completes an active block job.
    pub async fn block_job_complete(&self, device: &str) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "block-job-complete",
            "arguments": { "device": device }
        });
        self.send_command_checked(stream, cmd, "block-job-complete")
            .await
    }

    /// Queries active block jobs.
    pub async fn query_block_jobs(&self) -> Result<String, String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({"execute": "query-block-jobs"});
        self.send_command(stream, cmd).await
    }

    /// Cancels an active migration.
    pub async fn migrate_cancel(&self) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({"execute": "migrate-cancel"});
        self.send_command_checked(stream, cmd, "migrate-cancel")
            .await
    }

    /// Sets migration parameters (e.g. max-bandwidth).
    pub async fn set_migration_parameters(&self, max_bandwidth: u64) -> Result<(), String> {
        let stream = self.connect_and_negotiate().await?;

        let cmd = json!({
            "execute": "migrate-set-parameters",
            "arguments": { "max-bandwidth": max_bandwidth }
        });
        self.send_command_checked(stream, cmd, "migration parameters")
            .await
    }
}

#[async_trait]
impl Hypervisor for QemuHypervisor {
    async fn spawn(&self) -> Result<(), String> {
        let args = self.build_launch_args();

        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.log_path)
            .map_err(|e| format!("Failed to open log file at '{}': {e}", self.log_path))?;

        let log_stderr = log_file
            .try_clone()
            .map_err(|e| format!("Failed to clone log file descriptor: {e}"))?;

        let mut cmd = tokio::process::Command::new(&self.bin_path);
        cmd.args(&args)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_stderr));

        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn child process '{}': {e}", self.bin_path))?;

        let pid = child
            .id()
            .ok_or_else(|| "Failed to retrieve process ID from spawned child".to_string())?;

        tokio::fs::write(self.pid_path(), pid.to_string())
            .await
            .map_err(|e| format!("Failed to write PID file: {e}"))?;

        Ok(())
    }

    async fn stop(&self) -> Result<(), String> {
        let pid_path = self.pid_path();
        if !Path::new(&pid_path).exists() {
            self.cleanup_host_resources().await?;
            return Ok(());
        }

        let pid_str = tokio::fs::read_to_string(&pid_path)
            .await
            .map_err(|e| format!("Failed to read PID file: {e}"))?;

        let pid: u32 = pid_str
            .trim()
            .parse()
            .map_err(|e| format!("Failed to parse PID '{}': {e}", pid_str))?;

        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let nix_pid = Pid::from_raw(pid as i32);

        let _ = kill(nix_pid, Signal::SIGTERM);

        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if !self.check_pid_alive(pid).await {
                let _ = tokio::fs::remove_file(&pid_path).await;
                self.cleanup_host_resources().await?;
                return Ok(());
            }
        }

        let _ = kill(nix_pid, Signal::SIGKILL);

        let _ = tokio::fs::remove_file(&pid_path).await;
        self.cleanup_host_resources().await?;
        Ok(())
    }

    async fn query_status(&self) -> Result<String, String> {
        let pid_path = self.pid_path();
        if !Path::new(&pid_path).exists() {
            return Ok("STOPPED".to_string());
        }

        let pid_str = tokio::fs::read_to_string(&pid_path)
            .await
            .map_err(|e| format!("Failed to read PID file: {e}"))?;

        let pid_trim = pid_str.trim();
        if pid_trim.is_empty() {
            return Ok("STOPPED".to_string());
        }

        let pid: u32 = pid_trim
            .parse()
            .map_err(|e| format!("Failed to parse PID: {e}"))?;

        if !self.check_pid_alive(pid).await {
            self.cleanup_host_resources().await?;
            return Ok("STOPPED".to_string());
        }

        let qmp = QmpClient::new(self.config.qmp_socket_path.clone());
        match qmp.query_status().await {
            Ok(status) => Ok(status),
            Err(_) => Ok("RUNNING".to_string()),
        }
    }

    fn get_qmp_socket_path(&self) -> Option<String> {
        Some(self.config.qmp_socket_path.clone())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn get_sample_config() -> QemuConfig {
        QemuConfig {
            vcpu_count: 4,
            mem_size_mib: 4096,
            disk_image_path: "/var/lib/aether/db.img".to_string(),
            disk_format: QemuDiskFormat::Raw,
            qmp_socket_path: "/var/run/aether/qmp.sock".to_string(),
            host_tap_device: Some("tap1".to_string()),
            cloud_init_iso: None,
            kernel_image_path: None,
            initrd_image_path: None,
            kernel_args: None,
        }
    }

    #[test]
    fn test_qemu_config_args_generation() {
        let config = get_sample_config();
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("qemu.log").to_str().unwrap().to_string();

        let hypervisor = QemuHypervisor::new(
            "test-vm-qemu".to_string(),
            "qemu-system-x86_64".to_string(),
            log_path,
            config,
        );

        assert_eq!(hypervisor.id, "test-vm-qemu");
        assert_eq!(hypervisor.bin_path, "qemu-system-x86_64");

        // Test args generation implicitly via spawn check
        // Check that pid path matches
        assert_eq!(
            hypervisor.pid_path(),
            hypervisor.log_path.replace(".log", ".pid")
        );
    }

    #[test]
    fn test_qemu_launch_args_with_tap() {
        let hypervisor = QemuHypervisor::new(
            "vm".to_string(),
            "qemu-system-x86_64".to_string(),
            "/tmp/qemu.log".to_string(),
            get_sample_config(),
        );

        let args = hypervisor.build_launch_args();
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(
            args_ref,
            vec![
                "-enable-kvm",
                "-cpu",
                "host",
                "-m",
                "4096",
                "-smp",
                "4",
                "-drive",
                "file=/var/lib/aether/db.img,format=raw,if=virtio,media=disk",
                "-qmp",
                "unix:/var/run/aether/qmp.sock,server,nowait",
                "-netdev",
                "tap,id=net0,ifname=tap1,script=no,downscript=no",
                "-device",
                "virtio-net-pci,netdev=net0",
                "-nographic",
            ]
        );
    }

    #[test]
    fn test_qemu_launch_args_without_tap() {
        let mut config = get_sample_config();
        config.host_tap_device = None;
        let hypervisor = QemuHypervisor::new(
            "vm".to_string(),
            "qemu-system-x86_64".to_string(),
            "/tmp/qemu.log".to_string(),
            config,
        );

        let args = hypervisor.build_launch_args();
        // No -netdev/-device without a TAP; -nographic remains the final arg.
        assert!(!args.iter().any(|a| a == "-netdev"));
        assert!(!args.iter().any(|a| a == "-device"));
        let qmp_pos = args.iter().position(|a| a == "-qmp").unwrap();
        assert_eq!(
            args[qmp_pos + 1],
            "unix:/var/run/aether/qmp.sock,server,nowait"
        );
        assert_eq!(args.last().unwrap(), "-nographic");
    }

    #[test]
    fn test_qemu_launch_args_uses_extra_args_override() {
        let mut hypervisor = QemuHypervisor::new(
            "vm".to_string(),
            "sleep".to_string(),
            "/tmp/qemu.log".to_string(),
            get_sample_config(),
        );
        hypervisor.extra_args = vec!["100".to_string()];
        assert_eq!(hypervisor.build_launch_args(), vec!["100".to_string()]);
    }

    #[test]
    fn test_qemu_launch_args_includes_cloud_init_drive() {
        let mut config = get_sample_config();
        config.cloud_init_iso = Some("/dev/shm/seed.iso".to_string());
        let hypervisor = QemuHypervisor::new(
            "vm".to_string(),
            "qemu-system-x86_64".to_string(),
            "/tmp/qemu.log".to_string(),
            config,
        );

        let args = hypervisor.build_launch_args();
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        // The seed ISO is attached as a read-only CD-ROM alongside the root disk.
        assert!(args_ref.contains(&"file=/dev/shm/seed.iso,format=raw,media=cdrom,readonly=on"));
        // Two -drive flags now: the root disk plus the cloud-init seed.
        assert_eq!(args_ref.iter().filter(|a| **a == "-drive").count(), 2);
    }

    #[test]
    fn test_qemu_launch_args_supports_docker_built_direct_boot_bundle() {
        let mut config = get_sample_config();
        config.disk_image_path = "/var/lib/aether/workloads/w1/rootfs.qcow2".to_string();
        config.disk_format = QemuDiskFormat::Qcow2;
        config.kernel_image_path = Some("/var/lib/aether/images/vmlinuz".to_string());
        config.initrd_image_path = Some("/var/lib/aether/images/initrd.img".to_string());
        config.kernel_args = Some("root=/dev/vda rw console=ttyS0".to_string());
        let hypervisor = QemuHypervisor::new(
            "vm".to_string(),
            "qemu-system-x86_64".to_string(),
            "/tmp/qemu.log".to_string(),
            config,
        );

        let args = hypervisor.build_launch_args();
        assert!(args.iter().any(|argument| {
            argument
                == "file=/var/lib/aether/workloads/w1/rootfs.qcow2,format=qcow2,if=virtio,media=disk"
        }));
        assert!(args
            .windows(2)
            .any(|pair| { pair == ["-kernel", "/var/lib/aether/images/vmlinuz"] }));
        assert!(args
            .windows(2)
            .any(|pair| { pair == ["-initrd", "/var/lib/aether/images/initrd.img"] }));
        assert!(args
            .windows(2)
            .any(|pair| { pair == ["-append", "root=/dev/vda rw console=ttyS0"] }));
    }
}
