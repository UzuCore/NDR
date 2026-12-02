//! Parse WSL UNC and directly mapped drive paths without contacting the server.
//! Do not silently reinterpret ambiguous Windows filename syntax as Linux names.
use std::path::{Component, Path, Prefix};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WslPath {
    pub distro: String,
    pub components: Vec<String>,
}
fn safe_name(n: &str) -> bool {
    !n.is_empty()
        && n != "."
        && n != ".."
        && !n.contains(['\0', '/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !n.ends_with(['.', ' '])
}
fn unc(path: &Path) -> Option<WslPath> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let (server, share) = match prefix.kind() {
        Prefix::UNC(s, h) | Prefix::VerbatimUNC(s, h) => (s, h),
        _ => return None,
    };
    if !server.eq_ignore_ascii_case("wsl$") && !server.eq_ignore_ascii_case("wsl.localhost") {
        return None;
    }
    let distro = share.to_str()?.to_owned();
    if !safe_name(&distro) || distro.starts_with('-') || distro.contains(['\r', '\n']) {
        return None;
    }
    let mut result = Vec::new();
    for component in components {
        match component {
            Component::RootDir => {}
            Component::Normal(n) => {
                let n = n.to_str()?;
                if !safe_name(n) {
                    return None;
                }
                result.push(n.to_owned());
            }
            _ => return None,
        }
    }
    Some(WslPath {
        distro,
        components: result,
    })
}
fn mapped(path: &Path, target: &Path) -> Option<WslPath> {
    let mut result = unc(target)?;
    if !path.is_absolute() {
        return None;
    }
    for component in path.components().skip(1) {
        match component {
            Component::RootDir => {}
            Component::Normal(n) => {
                let n = n.to_str()?;
                if !safe_name(n) {
                    return None;
                }
                result.components.push(n.to_owned());
            }
            _ => return None,
        }
    }
    Some(result)
}
fn mapped_target(path: &Path) -> Option<String> {
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return None;
    }
    if !path.is_absolute() {
        return None;
    }
    // QueryDosDevice is a local device-name query, not a share connection.
    crate::native::drive_unc_target(path)
}
/// Read-only coalescing is stricter than operation reservation. Only direct
/// UNC aliases are shared, with exact Linux child names. Mapped letters can
/// be reassigned during a scan, so do not use them as cross-path cache keys.
pub(crate) fn same_unc_location(a: &Path, b: &Path) -> bool {
    let Some(a) = unc(a) else { return false };
    let Some(b) = unc(b) else { return false };
    a.distro.eq_ignore_ascii_case(&b.distro) && a.components == b.components
}
pub(crate) fn parse(path: &Path) -> Option<WslPath> {
    if let Some(p) = unc(path) {
        return Some(p);
    }
    mapped(path, Path::new(&mapped_target(path)?))
}
pub(crate) fn is_wsl(path: &Path) -> bool {
    if let Some(Component::Prefix(p)) = path.components().next()
        && let Prefix::UNC(s, _) | Prefix::VerbatimUNC(s, _) = p.kind()
    {
        return s.eq_ignore_ascii_case("wsl$") || s.eq_ignore_ascii_case("wsl.localhost");
    }
    mapped_target(path).is_some_and(|target|{
        matches!(Path::new(&target).components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::UNC(s,_)|Prefix::VerbatimUNC(s,_) if s.eq_ignore_ascii_case("wsl$")||s.eq_ignore_ascii_case("wsl.localhost")))
    })
}
impl WslPath {
    /// Conservative operation/overlap key: aliases collapse; case variants
    /// may conflict (important when the WSL path is on a Windows mount).
    pub fn key(&self) -> String {
        let mut key = format!("\\\\wsl.localhost\\{}", self.distro.to_lowercase());
        for part in &self.components {
            key.push('\\');
            key.push_str(&part.to_lowercase());
        }
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wsl_path_aliases_and_mapped_subfolder_components() {
        let a = unc(Path::new(r"\\wsl$\Ubuntu\home\Case")).unwrap();
        let b = unc(Path::new(r"\\?\UNC\WSL.LOCALHOST\ubuntu\home\Case")).unwrap();
        assert_eq!(a.key(), b.key());
        let c = mapped(
            Path::new(r"X:\Case"),
            Path::new(r"\\wsl.localhost\Ubuntu\home"),
        )
        .unwrap();
        assert_eq!(a, c);
        assert!(
            unc(Path::new(r"\\wsl.localhost\Ubuntu\"))
                .unwrap()
                .components
                .is_empty()
        );
        for p in [
            r"\\wsl.localhost\Ubuntu\tmp\..\etc",
            r"\\wsl.localhost\Ubuntu\tmp\file:stream",
            r"\\wsl.localhost\Ubuntu\tmp\bad.",
            r"\\server\Ubuntu\tmp",
        ] {
            assert!(unc(Path::new(p)).is_none(), "{p}");
        }
        assert!(
            mapped(
                Path::new(r"X:relative"),
                Path::new(r"\\wsl.localhost\Ubuntu\home")
            )
            .is_none()
        );
    }
}
