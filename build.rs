use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.ico");

    // release 构建写入 requireAdministrator 清单，避免点击清理时重启自身；
    // debug 保持不提权，方便直接调试界面。
    //
    // 清单作为 RT_MANIFEST 资源一起打包，不再用 /MANIFEST:EMBED，
    // 否则链接器会再生成一个 .rsrc 节并报 LNK4078。
    let manifest = (std::env::var("PROFILE").as_deref() == Ok("release")).then_some(MANIFEST);

    if let Some(resource) = build_resources(manifest) {
        println!("cargo:rustc-link-arg={}", resource.display());
    }

    build_tap();
}

/// 构建任务栏注入 DLL 并复制到 OUT_DIR，供主程序 `include_bytes!` 内嵌。
///
/// 该 DLL 是独立 crate，用它自己的 target 目录构建，避免和外层构建争用产物锁。
fn build_tap() {
    println!("cargo:rerun-if-changed=taskbar-tap/Cargo.toml");
    println!("cargo:rerun-if-changed=taskbar-tap/src/lib.rs");

    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("缺少 CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("缺少 OUT_DIR"));
    let target = std::env::var("TARGET").expect("缺少 TARGET");
    let target_dir = manifest_dir.join("target").join("taskbar-tap");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let status = std::process::Command::new(cargo)
        .current_dir(&manifest_dir)
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(manifest_dir.join("taskbar-tap").join("Cargo.toml"))
        .arg("--target")
        .arg(&target)
        .arg("--target-dir")
        .arg(&target_dir)
        .status()
        .expect("无法启动 cargo 构建任务栏注入 DLL");

    assert!(status.success(), "任务栏注入 DLL 构建失败");

    let dll = target_dir.join(&target).join("release").join("memreduct_tap.dll");
    let dest = out_dir.join("memreduct_tap.dll");

    std::fs::copy(&dll, &dest)
        .unwrap_or_else(|error| panic!("复制 {} 失败：{error}", dll.display()));
}

const MANIFEST: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n",
    "<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">\r\n",
    "  <trustInfo xmlns=\"urn:schemas-microsoft-com:asm.v3\">\r\n",
    "    <security>\r\n",
    "      <requestedPrivileges>\r\n",
    "        <requestedExecutionLevel level=\"requireAdministrator\" uiAccess=\"false\" />\r\n",
    "      </requestedPrivileges>\r\n",
    "    </security>\r\n",
    "  </trustInfo>\r\n",
    "</assembly>\r\n",
);

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;
const ICON_ID: u16 = 1;

/// 把 `assets/app.ico`（以及可选的 UAC 清单）打包成链接器可用的资源文件。
///
/// 这里直接按 RES 格式写字节，不依赖 Windows SDK 的 `rc.exe`，
/// 因此在只有链接器的环境下也能成功嵌入图标。
fn build_resources(manifest: Option<&str>) -> Option<PathBuf> {
    let icon = std::fs::read("assets/app.ico").ok()?;

    if icon.len() < 6 {
        return None;
    }

    let count = u16::from_le_bytes([icon[4], icon[5]]) as usize;
    let mut images = Vec::with_capacity(count);
    let mut resource = Vec::new();

    for index in 0..count {
        let entry = 6 + index * 16;

        if entry + 16 > icon.len() {
            return None;
        }

        let width = icon[entry];
        let height = icon[entry + 1];
        let planes = u16::from_le_bytes([icon[entry + 4], icon[entry + 5]]);
        let bit_count = u16::from_le_bytes([icon[entry + 6], icon[entry + 7]]);
        let size = u32::from_le_bytes([
            icon[entry + 8],
            icon[entry + 9],
            icon[entry + 10],
            icon[entry + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            icon[entry + 12],
            icon[entry + 13],
            icon[entry + 14],
            icon[entry + 15],
        ]) as usize;

        if offset + size > icon.len() {
            return None;
        }

        // 每张图各占一个 RT_ICON，ID 从 1 开始
        push_entry(&mut resource, RT_ICON, index as u16 + 1, &icon[offset..offset + size]);
        images.push((width, height, planes, bit_count, size as u32));
    }

    // RT_GROUP_ICON 把各尺寸图片串起来
    let mut group = Vec::new();

    group.extend_from_slice(&0u16.to_le_bytes()); // 保留
    group.extend_from_slice(&1u16.to_le_bytes()); // 类型：图标
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());

    for (index, (width, height, planes, bit_count, size)) in images.iter().enumerate() {
        group.push(*width);
        group.push(*height);
        group.push(0); // 调色板颜色数
        group.push(0); // 保留
        group.extend_from_slice(&planes.to_le_bytes());
        group.extend_from_slice(&bit_count.to_le_bytes());
        group.extend_from_slice(&size.to_le_bytes());
        group.extend_from_slice(&(index as u16 + 1).to_le_bytes());
    }

    push_entry(&mut resource, RT_GROUP_ICON, ICON_ID, &group);

    if let Some(manifest) = manifest {
        push_entry(&mut resource, RT_MANIFEST, 1, manifest.as_bytes());
    }

    // 结尾不要再补 32 字节零：新版 cvtres/link 会把它当成一条空资源而报 CVT1107
    let path = PathBuf::from(std::env::var_os("OUT_DIR")?).join("app.res");

    std::fs::write(&path, &resource).ok()?;

    // 新版 link.exe 不能直接吃手写的 .res（会报 LNK1136），先用 cvtres 转成 COFF 对象
    if let Some(object) = convert_res_to_obj(&path) {
        return Some(object);
    }

    Some(path)
}

/// 调用 cvtres 把 `.res` 转成 `.obj`，链接器对 COFF 对象没有兼容问题。
fn convert_res_to_obj(resource: &std::path::Path) -> Option<PathBuf> {
    let cvtres = find_cvtres()?;
    let object = resource.with_extension("obj");

    let machine = match std::env::var("TARGET").as_deref() {
        Ok("aarch64-pc-windows-msvc") => "ARM64",
        Ok("i686-pc-windows-msvc") => "X86",
        _ => "X64",
    };

    let status = std::process::Command::new(cvtres)
        .arg("/NOLOGO")
        .arg(format!("/MACHINE:{machine}"))
        .arg(format!("/OUT:{}", object.display()))
        .arg(resource)
        .status()
        .ok()?;

    if status.success() && object.is_file() {
        Some(object)
    } else {
        None
    }
}

fn find_cvtres() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("CVTRES") {
        let path = PathBuf::from(explicit);

        if path.is_file() {
            return Some(path);
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            let candidate = directory.join("cvtres.exe");

            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Visual Studio 安装目录：<VS>\<版本>\<版本变体>\VC\Tools\MSVC\<工具集>\bin\Host*\*\
    let root = std::env::var_os("ProgramFiles(x86)")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)?
        .join("Microsoft Visual Studio");

    for edition in std::fs::read_dir(root).ok()?.flatten() {
        for variant in std::fs::read_dir(edition.path()).ok()?.flatten() {
            let vc = variant.path().join("VC").join("Tools").join("MSVC");

            for version in std::fs::read_dir(vc).ok()?.flatten() {
                for host in std::fs::read_dir(version.path().join("bin")).ok()?.flatten() {
                    for arch in std::fs::read_dir(host.path()).ok()?.flatten() {
                        let candidate = arch.path().join("cvtres.exe");

                        if candidate.is_file() {
                            return Some(candidate);
                        }
                    }
                }
            }
        }
    }

    None
}

/// 写入一条 RES 资源记录（类型与名称都用序数，因此头部固定 32 字节）。
fn push_entry(resource: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    resource.extend_from_slice(&(data.len() as u32).to_le_bytes()); // 数据长度
    resource.extend_from_slice(&32u32.to_le_bytes()); // 头部长度

    resource.extend_from_slice(&0xFFFFu16.to_le_bytes()); // 类型为序数
    resource.extend_from_slice(&kind.to_le_bytes());
    resource.extend_from_slice(&0xFFFFu16.to_le_bytes()); // 名称为序数
    resource.extend_from_slice(&name.to_le_bytes());

    resource.extend_from_slice(&0u32.to_le_bytes()); // 数据版本
    resource.extend_from_slice(&0x1030u16.to_le_bytes()); // MOVEABLE | PURE | DISCARDABLE
    resource.extend_from_slice(&0x0409u16.to_le_bytes()); // 语言：en-US
    resource.extend_from_slice(&0u32.to_le_bytes()); // 版本
    resource.extend_from_slice(&0u32.to_le_bytes()); // 附加信息

    resource.extend_from_slice(data);

    while resource.len() % 4 != 0 {
        resource.push(0);
    }
}
