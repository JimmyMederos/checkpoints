//! Read-only attribution during the existing walk. These labels never enter
//! ignore rules, fingerprints, rescue selection, or trim decisions.
use checkpoint_fs::EntryKind;

pub type Bucket = (&'static str, &'static str);

#[derive(Clone, Copy, Default)]
pub(super) struct Scope {
    pub bucket: Option<Bucket>,
    node: bool,
    cargo: bool,
    maven: bool,
    gradle: bool,
    dotnet: bool,
    go: bool,
}

impl Scope {
    pub fn enter<'a>(
        self,
        prefix: &str,
        entries: impl Iterator<Item = (&'a str, EntryKind)>,
    ) -> Self {
        // Attribute nested output to its outermost owner only.
        if self.bucket.is_some() {
            return self;
        }
        let mut here = Self::default();
        let mut venv = false;
        let mut pyc = false;
        let mut cmake = false;
        let mut cmake_files = false;
        let mut classes = false;
        let mut assets = false;
        let mut config = false;
        let mut modules = false;
        let mut trim = false;
        let mut rust = false;
        for (name, kind) in entries {
            match kind {
                EntryKind::File => match name {
                    "package.json" => here.node = true,
                    "Cargo.toml" => here.cargo = true,
                    "go.mod" => here.go = true,
                    "pom.xml" => here.maven = true,
                    "build.gradle" | "build.gradle.kts" => here.gradle = true,
                    "pyvenv.cfg" => venv = true,
                    "CMakeCache.txt" => cmake = true,
                    "project.assets.json" => assets = true,
                    "modules.txt" => modules = true,
                    "trim.txt" => trim = true,
                    ".rustc_info.json" => rust = true,
                    _ if name.ends_with(".pyc") => pyc = true,
                    _ if [".csproj", ".fsproj", ".vbproj"]
                        .iter()
                        .any(|suffix| name.ends_with(suffix)) =>
                    {
                        here.dotnet = true
                    }
                    _ => {}
                },
                EntryKind::Dir => match name {
                    "CMakeFiles" => cmake_files = true,
                    "classes" | "maven-status" => classes = true,
                    "Debug" | "Release" => config = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let name = prefix
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        here.bucket = match name {
            "" => None,
            "node_modules" if self.node => Some(("node", "dependencies")),
            ".next" if self.node => Some(("node", "artifacts")),
            "__pycache__" if pyc => Some(("python", "cache")),
            _ if venv => Some(("python", "dependencies")),
            "target" if self.maven && classes => Some(("maven", "artifacts")),
            "build" if self.gradle && classes => Some(("gradle", "artifacts")),
            "target" if self.cargo && rust => Some(("cargo", "artifacts")),
            "obj" if self.dotnet && assets => Some(("dotnet", "artifacts")),
            "bin" if self.dotnet && config => Some(("dotnet", "artifacts")),
            "vendor" if self.go && modules => Some(("go", "dependencies")),
            "go-build" if self.go && trim => Some(("go", "cache")),
            _ if cmake && cmake_files => Some(("cmake", "artifacts")),
            _ => None,
        };
        here
    }
}
