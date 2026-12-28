pub mod device;
pub mod downloader;
pub mod ext2;
pub mod image;
pub mod iso;
pub mod paths;
pub mod profile;
pub mod runner;
pub mod settings;
pub mod validate;

pub use device::{CreateDeviceRequest, DeviceConfig, DeviceManager, DeviceStatus};
pub use image::{
    detect_kernel_arch, sha256_file, ImageConfig, ImageRegistry, KernelArch, ResolvedImageFiles,
};
pub use paths::ManagerPaths;
pub use profile::{
    ensure_initrd_profile_hook, profile_cmdline_args, DeviceProfile, ProfileCatalog,
};
pub use runner::{
    ensure_device_disk, find_amulator_binary, run_doctor, snapshot_device, start_device,
    stop_device, validate_device_with_image, DoctorCheck, DoctorReport,
};
pub use settings::{detect_adb_path, ManagerSettings};
pub use validate::ValidationError;

#[cfg(test)]
mod tests {
    use super::*;
    use validate::{validate_relative_subpath, validate_safe_id};

    #[test]
    fn rejects_path_traversal_and_bad_ids() {
        assert!(validate_safe_id("../etc").is_err());
        assert!(validate_safe_id("foo/bar").is_err());
        assert!(validate_safe_id(".hidden").is_err());
        assert!(validate_safe_id("").is_err());
        assert!(validate_safe_id("pixel-3_test").is_ok());

        assert!(validate_relative_subpath("/etc/passwd").is_err());
        assert!(validate_relative_subpath("../../evil").is_err());
        assert!(validate_relative_subpath("dir/../evil").is_err());
        assert!(validate_relative_subpath("kernel").is_ok());
    }

    #[test]
    fn validates_profiles_and_rejects_corrupt_toml() {
        let dir = std::env::temp_dir().join("amulator-mgr-test-profiles");
        let _ = std::fs::remove_dir_all(&dir);
        let paths = ManagerPaths::with_root(&dir);
        let cat = ProfileCatalog::load_or_seed(&paths).unwrap();
        assert!(cat.profiles.len() >= 12);
        assert!(cat.find("pixel-3").is_some());
        assert!(cat.find("galaxy-s23").is_some());
        assert!(cat.find("generic-tablet").is_some());

        // Corrupt / malicious profile field rejected
        let bad = r#"
[[profiles]]
id = "../bad"
brand = "google"
model = "Pixel; rm -rf /"
resolution = "1080x2160"
dpi = 440
default_ram = "4G"
default_cpus = 4
manufacturer = "Google"
device = "blueline"
name = "blueline"
"#;
        assert!(ProfileCatalog::parse_and_validate(bad).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_toml_roundtrip_and_image_compat_checks() {
        let dir = std::env::temp_dir().join("amulator-mgr-test-devices");
        let _ = std::fs::remove_dir_all(&dir);
        let paths = ManagerPaths::with_root(&dir);
        let cat = ProfileCatalog::load_or_seed(&paths).unwrap();
        let prof = cat.find("pixel-4a").unwrap();

        let dev = DeviceManager::create(
            &paths,
            prof,
            CreateDeviceRequest {
                name: "Test Pixel 4a".into(),
                profile_id: prof.id.clone(),
                image_id: "bliss".into(),
                resolution: None,
                dpi: None,
                ram: None,
                cpus: None,
                gpu_mode: "software".into(),
                data_disk_size_mb: 8192,
                extra_cmdline: String::new(),
                port_forwards: Vec::new(),
            },
        )
        .unwrap();
        let bliss = ImageRegistry::get(&paths, "bliss").unwrap();
        // Software GPU must be rejected on BlissOS
        assert!(validate_device_with_image(&dev, &bliss).is_err());

        // Corrupt device.toml rejected
        std::fs::write(paths.device_toml(&dev.id).unwrap(), "not = valid [toml").unwrap();
        assert!(DeviceManager::get(&paths, &dev.id).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_kernel_arch_and_refuses_arm() {
        let mut x86_64 = vec![0u8; 0x300];
        x86_64[0x202..0x206].copy_from_slice(b"HdrS");
        x86_64[0x236..0x238].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(detect_kernel_arch(&x86_64), KernelArch::X86_64);

        let mut arm64 = vec![0u8; 0x100];
        arm64[0x38..0x3c].copy_from_slice(b"ARMd");
        assert_eq!(detect_kernel_arch(&arm64), KernelArch::Arm64);

        let mut boot_img = vec![0u8; 64];
        boot_img[0..8].copy_from_slice(b"ANDROID!");
        assert_eq!(detect_kernel_arch(&boot_img), KernelArch::AndroidBootImg);
    }
}
