//! The CLI's built-in CPU profiles: the check of the `--cpu-profile` that a sandbox records, and
//! the CPU-profile guidance that `nvx run` prints after OpenVMM fails a cold boot on a host whose
//! CPU no built-in CPU profile serves.
//!
//! OpenVMM presents each guest a CPU profile, by default the built-in profile of the host CPU's
//! generation (`doc/usage.md`, "CPU profiles"). `cpu_generations.json` copies the identity of
//! every profile that OpenVMM pins, from its document in `vmm_core/cpu_profile/profiles/` of the
//! OpenVMM submodule: its ID, the vendor of its CPUs, and its generation's name and CPU models,
//! each a display family, a display model, and the first and last of its steppings. The revisions
//! of a generation's profile share its generation, which the guidance lists once.
//! `tests/openvmm_cpu_profiles.rs` compares the copy with the submodule's documents.
//! [`HostCpu::current`] identifies the host CPU with CPUID, as OpenVMM does.
//!
//! A cold boot takes `--cpu-profile auto`, `host`, or the ID of a pinned profile: OpenVMM refuses
//! any other ID with `E_PROFILE_UNKNOWN`, whatever the host, since a host profile has no ID by
//! which a cold boot selects it. [`request_problem`] refuses those IDs, so that `sandbox
//! provision` records no profile that every start of its sandbox would fail on.
//!
//! On an Intel or AMD CPU that no built-in profile serves, `--cpu-profile auto`, the default, falls
//! back to a profile derived from the host, which OpenVMM warns about, and on another vendor's
//! CPU, `auto` and `host` fail with `E_PROFILE_HOST_UNKNOWN`. OpenVMM keeps its standard error on
//! the terminal, so `nvx run` cannot read the code that ended a cold boot: [`guidance`] says
//! what `auto` does on such a CPU, and on an Intel or AMD CPU, asks for the CPU's fingerprint,
//! from which NVX can add a built-in profile for it. An explicit profile ID fails with its own
//! code, and `host` on an Intel or AMD CPU with OpenVMM's own explanation, which need none.

use serde::Deserialize;

use super::percent;

/// The identities of the built-in CPU profiles, in the order in which [`guidance`] lists their
/// generations.
const CATALOG: &str = include_str!("cpu_generations.json");
/// The `--cpu-profile` of OpenVMM's default: the built-in profile of the host CPU's generation.
const AUTO_PROFILE: &str = "auto";
/// The `--cpu-profile` of a profile that OpenVMM derives from the host that it runs on.
const HOST_PROFILE: &str = "host";
/// The code with which OpenVMM fails a cold boot where no CPU profile serves the host's CPU.
const PROFILE_HOST_UNKNOWN: &str = "E_PROFILE_HOST_UNKNOWN";
/// The marker that leads OpenVMM's warning of each cold boot whose `--cpu-profile auto` falls back
/// to a host profile.
const FALLBACK_MARKER: &str = "NVX-CPU-PROFILE-FALLBACK:";
/// NVX's issue form that requests a built-in CPU profile for a CPU.
const REQUEST_URL: &str = "https://github.com/microsoft/nvx/issues/new?template=cpu-profile.yml";
/// The CPUID vendor string of Intel's CPUs.
const INTEL_VENDOR: &str = "GenuineIntel";
/// The CPUID vendor string of AMD's CPUs.
const AMD_VENDOR: &str = "AuthenticAMD";
/// The vendors whose CPUs host profiles serve, by their CPUID vendor strings.
const HOST_PROFILE_VENDORS: [&str; 2] = [INTEL_VENDOR, AMD_VENDOR];
/// The last stepping that a CPU can report: the largest value of the signature's stepping field,
/// so that a generation that covers steppings 0 through it covers every stepping of its models.
const LAST_STEPPING: u32 = SignatureField::STEPPING.max();

/// A CPU model of a generation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CpuModel {
    /// The display family.
    family: u32,
    /// The display model.
    model: u32,
    /// The first and the last stepping that the generation covers.
    steppings: [u32; 2],
}

impl CpuModel {
    /// Returns the model as the guidance names it: `6/106`, or `6/85 steppings 0-4` if the
    /// generation covers only some of its steppings.
    fn describe(&self) -> String {
        let name = format!("{}/{}", self.family, self.model);
        match self.steppings {
            [0, LAST_STEPPING] => name,
            [first, last] => format!("{name} steppings {first}-{last}"),
        }
    }
}

/// The CPU generation that a built-in profile serves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    /// The generation's name, such as `skylake-sp`.
    name: String,
    /// The generation's CPU models.
    cpus: Vec<CpuModel>,
}

/// The identity of a built-in CPU profile.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    /// The profile's ID, such as `intel.skylake-sp.v1`.
    id: String,
    /// The CPUID vendor string of the generation's CPUs, such as `GenuineIntel`.
    vendor: String,
    /// The generation that the profile serves.
    generation: Generation,
}

impl Profile {
    /// Returns whether the profile serves `cpu`.
    fn serves(&self, cpu: &HostCpu) -> bool {
        self.vendor == cpu.vendor
            && self.generation.cpus.iter().any(|model| {
                (model.family, model.model) == (cpu.family, cpu.model)
                    && (model.steppings[0]..=model.steppings[1]).contains(&cpu.stepping)
            })
    }

    /// Returns the profile's generation and its CPU models, such as `alderlake 6/151 and 6/154`.
    fn describe(&self) -> String {
        let cpus: Vec<String> = self
            .generation
            .cpus
            .iter()
            .map(CpuModel::describe)
            .collect();
        format!("{} {}", self.generation.name, cpus.join(" and "))
    }
}

/// Returns the built-in CPU profiles of [`CATALOG`].
fn catalog() -> Vec<Profile> {
    serde_json::from_str(CATALOG).expect("cpu_generations.json lists the built-in CPU profiles")
}

/// Pinned profile digests; `openvmm_cpu_profiles` checks drift at submodule pin promotion.
#[cfg(any(test, target_os = "linux"))]
const PROFILE_DIGESTS: [(&str, &str); 10] = [
    (
        "intel.skylake-sp.v1",
        "b36ef861ffec67350a28faff8c446d5a19f78d6d58862378fa9d2282dad87492",
    ),
    (
        "intel.icelake-sp.v1",
        "a35f3bb9bc30337b8b76af4939d5914f878ac7dc2a2d6d9d6bf4d8278b91f301",
    ),
    (
        "intel.emeraldrapids.v1",
        "73c084783f26df29871c72200ea34470e4afec6187bf96de6ac051dbaed6727d",
    ),
    (
        "intel.graniterapids.v1",
        "362212bdc29d955b02f294878cc3a9f7a557572c5e36dc2710ecd4790e9c71f1",
    ),
    (
        "intel.alderlake.v1",
        "2dfb6ccfd5a195b1614e6d963615c3372f40806b8f19b0d8425142f8c18a0c2e",
    ),
    (
        "amd.milan.v1",
        "463ee0368dc01bf56a3ab1157d62b21b51d11b3dcccb46c804864748ef696543",
    ),
    (
        "amd.genoa.v1",
        "894ac647399039242eb0f0e6582e91691234446ebc9362576d7c5613f34b966b",
    ),
    (
        "amd.genoa.v2",
        "8ee00e9ee8fd5defe3eebdc343733195d477f5f3449defa403f616d530a84839",
    ),
    (
        "amd.turin.v1",
        "0d9d044922eae3f27442178249f0b60feb0db07efe446e6641a1fcbfbb3a04ff",
    ),
    (
        "amd.turin.v2",
        "a02762733623b106eb9b2a801006dab41088315ca2708f0e0f5ddee19900d731",
    ),
];

/// Checks exactly the destination inputs of OpenVMM's check_generation, without derivation.
#[cfg(target_os = "linux")]
pub(super) fn restore_generation(
    id: &str,
    digest: &[u8; 32],
    document: &[u8],
) -> crate::Result<()> {
    let host = HostCpu::current()
        .ok_or_else(|| crate::Error::unsupported("the destination CPU cannot be identified"))?;
    check_restore_generation(id, digest, document, &host)
}

#[cfg(any(test, target_os = "linux"))]
fn check_restore_generation(
    id: &str,
    digest: &[u8; 32],
    document: &[u8],
    host: &HostCpu,
) -> crate::Result<()> {
    let mut parts = id.split('.');
    let host_profile = matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(vendor), Some("host"), Some(revision), None)
            if !vendor.is_empty() && vendor.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && revision.strip_prefix('v').is_some_and(|r| !r.is_empty() && !r.starts_with('0') && r.bytes().all(|b| b.is_ascii_digit())));
    if host_profile {
        let value: serde_json::Value = serde_json::from_slice(document).map_err(|error| {
            crate::Error::io("the host CPU-profile generation is malformed").with_source(error)
        })?;
        let vendor = value
            .get("vendor")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| crate::Error::io("the host CPU-profile vendor is missing"))?;
        let cpus: Vec<CpuModel> = serde_json::from_value(
            value
                .get("generation")
                .and_then(|g| g.get("cpus"))
                .cloned()
                .ok_or_else(|| crate::Error::io("the host CPU-profile CPU models are missing"))?,
        )
        .map_err(|error| {
            crate::Error::io("the host CPU-profile CPU models are malformed").with_source(error)
        })?;
        if vendor == host.vendor
            && cpus.iter().any(|cpu| {
                cpu.family == host.family
                    && cpu.model == host.model
                    && (cpu.steppings[0]..=cpu.steppings[1]).contains(&host.stepping)
            })
        {
            return Ok(());
        }
    } else {
        let profile = catalog()
            .into_iter()
            .find(|profile| profile.id == id)
            .ok_or_else(|| {
                crate::Error::unsupported(
                    "the recorded CPU profile is neither a host profile nor pinned in this build",
                )
            })?;
        let expected = PROFILE_DIGESTS
            .iter()
            .find(|(profile, _)| *profile == id)
            .map(|(_, digest)| *digest)
            .ok_or_else(|| {
                crate::Error::unsupported("the recorded pinned CPU profile is unknown")
            })?;
        if crate::hex::hex(digest) != expected {
            return Err(crate::Error::unsupported(
                "the recorded pinned CPU-profile digest differs from this build",
            ));
        }
        if profile.serves(host) {
            return Ok(());
        }
    }
    Err(crate::Error::unsupported(
        "the destination CPU is not in the recorded profile's generation",
    ))
}

/// Returns why `profile` is no `--cpu-profile` that every cold boot of a sandbox can take, or
/// `None` for one: [`AUTO_PROFILE`], [`HOST_PROFILE`], or the ID of a built-in profile of
/// [`CATALOG`], as the [module](self) describes. The message lists the built-in IDs, as
/// OpenVMM's `E_PROFILE_UNKNOWN` does.
pub(super) fn request_problem(profile: &str) -> Option<String> {
    let catalog = catalog();
    if [AUTO_PROFILE, HOST_PROFILE].contains(&profile)
        || catalog.iter().any(|built_in| built_in.id == profile)
    {
        return None;
    }
    let ids: Vec<&str> = catalog
        .iter()
        .map(|built_in| built_in.id.as_str())
        .collect();
    Some(format!(
        "CPU profile {profile:?} must be \"{AUTO_PROFILE}\", \"{HOST_PROFILE}\", or the ID, \
         VENDOR.GENERATION.vREVISION, of a built-in profile: {}",
        ids.join(", ")
    ))
}

/// Returns the generations of the built-in profiles in `catalog` as the guidance lists them, such
/// as `milan 25/1, genoa 25/17`: each once, in the order of its first profile, since the revisions
/// of a generation's profile share it.
fn describe_generations(catalog: &[Profile]) -> String {
    let mut generations: Vec<String> = Vec::new();
    for generation in catalog.iter().map(Profile::describe) {
        if !generations.contains(&generation) {
            generations.push(generation);
        }
    }
    generations.join(", ")
}

/// A bit field of the processor signature that CPUID leaf 1 returns in EAX: `width` bits from bit
/// `shift`, as Intel's SDM (volume 2A, CPUID, "Version Information") and AMD's APM (volume 3,
/// CPUID Fn0000_0001_EAX) lay it out.
#[derive(Clone, Copy, Debug)]
struct SignatureField {
    /// The field's lowest bit.
    shift: u32,
    /// The field's number of bits.
    width: u32,
}

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
impl SignatureField {
    /// The stepping, bits 3:0.
    const STEPPING: Self = Self { shift: 0, width: 4 };
    /// The base model, bits 7:4.
    const MODEL: Self = Self { shift: 4, width: 4 };
    /// The base family, bits 11:8.
    const FAMILY: Self = Self { shift: 8, width: 4 };
    /// The extended model, bits 19:16, the high bits of an extended display model.
    const EXTENDED_MODEL: Self = Self {
        shift: 16,
        width: 4,
    };
    /// The extended family, bits 27:20, which an extended display family adds.
    const EXTENDED_FAMILY: Self = Self {
        shift: 20,
        width: 8,
    };

    /// Returns the largest value that the field holds.
    const fn max(self) -> u32 {
        (1 << self.width) - 1
    }

    /// Returns the field's value in `signature`.
    const fn read(self, signature: u32) -> u32 {
        (signature >> self.shift) & self.max()
    }
}

/// A host CPU, as CPUID identifies it. Only x86-64 hosts have CPUID, so elsewhere, nothing
/// identifies one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub(super) struct HostCpu {
    /// The vendor string of CPUID leaf 0, such as `GenuineIntel`.
    vendor: String,
    /// The display family.
    family: u32,
    /// The display model.
    model: u32,
    /// The stepping.
    stepping: u32,
    /// The brand string of CPUID leaves 0x80000002 to 0x80000004, or nothing.
    brand: String,
}

impl HostCpu {
    /// Identifies the CPU that this process runs on, or returns `None` on a host without CPUID,
    /// which is not an x86-64 host.
    pub(super) fn current() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(Self::from_cpuid(cpuid))
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            None
        }
    }

    /// Identifies the CPU from `cpuid`, which returns EAX, EBX, ECX, and EDX of a leaf, as
    /// OpenVMM's `cpu_profile` crate identifies it: Intel extends the model for families 6 and 15,
    /// and AMD only for family 15.
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    fn from_cpuid(mut cpuid: impl FnMut(u32) -> [u32; 4]) -> Self {
        /// The CPUID leaf that returns the highest basic leaf in EAX and the vendor string in
        /// EBX, EDX, and ECX.
        const VENDOR_LEAF: u32 = 0;
        /// The CPUID leaf that returns the processor signature in EAX.
        const SIGNATURE_LEAF: u32 = 1;
        /// The base family whose display family adds the extended family, and whose display
        /// model every vendor extends.
        const EXTENDED_BASE_FAMILY: u32 = 0xf;
        /// The base family whose display model Intel, and Intel alone, extends too.
        const INTEL_EXTENDED_MODEL_FAMILY: u32 = 6;
        /// CPUID's extended-function query returns the maximum supported extended leaf in EAX.
        const EXTENDED_FUNCTIONS: u32 = 0x8000_0000;
        /// The first of the three CPUID leaves holding the brand string in EAX/EBX/ECX/EDX order.
        const BRAND_FIRST_LEAF: u32 = 0x8000_0002;
        /// The last brand-string leaf, which must be supported before reading the whole string.
        const BRAND_LAST_LEAF: u32 = 0x8000_0004;

        let [max_basic, ebx, ecx, edx] = cpuid(VENDOR_LEAF);
        let vendor = register_text(&[ebx, edx, ecx]);
        let signature = if max_basic >= SIGNATURE_LEAF {
            cpuid(SIGNATURE_LEAF)[0]
        } else {
            0
        };
        let brand = if cpuid(EXTENDED_FUNCTIONS)[0] >= BRAND_LAST_LEAF {
            let registers: Vec<u32> = (BRAND_FIRST_LEAF..=BRAND_LAST_LEAF)
                .flat_map(&mut cpuid)
                .collect();
            register_text(&registers)
        } else {
            String::new()
        };
        let stepping = SignatureField::STEPPING.read(signature);
        let base_model = SignatureField::MODEL.read(signature);
        let base_family = SignatureField::FAMILY.read(signature);
        let family = if base_family == EXTENDED_BASE_FAMILY {
            base_family + SignatureField::EXTENDED_FAMILY.read(signature)
        } else {
            base_family
        };
        let extended = base_family == EXTENDED_BASE_FAMILY
            || (base_family == INTEL_EXTENDED_MODEL_FAMILY && vendor == INTEL_VENDOR);
        let model = if extended {
            (SignatureField::EXTENDED_MODEL.read(signature) << SignatureField::MODEL.width)
                | base_model
        } else {
            base_model
        };
        Self {
            vendor,
            family,
            model,
            stepping,
            brand,
        }
    }

    /// Returns the CPU's vendor and display family, model, and stepping, such as
    /// `GenuineIntel 6/173/1`.
    fn signature(&self) -> String {
        format!(
            "{} {}/{}/{}",
            self.vendor, self.family, self.model, self.stepping
        )
    }

    /// Returns the CPU as the guidance names it: its signature and its brand string, if any, such
    /// as `GenuineIntel 6/173/1 (Intel(R) Xeon(R) 6973P-C)`.
    fn describe(&self) -> String {
        if self.brand.is_empty() {
            self.signature()
        } else {
            format!("{} ({})", self.signature(), self.brand)
        }
    }

    /// Returns the link to the CPU profile request form for the CPU, which prefills the form's
    /// title and CPU fields, as OpenVMM's fallback warning does.
    fn request_url(&self) -> String {
        let mut url = format!(
            "{REQUEST_URL}&title={}&signature={}",
            percent::encode(&format!("CPU profile: {}", self.describe())),
            percent::encode(&self.signature())
        );
        if !self.brand.is_empty() {
            url.push_str("&cpu=");
            url.push_str(&percent::encode(&self.brand));
        }
        url
    }
}

/// Runs CPUID with `leaf` and subleaf 0, and returns EAX, EBX, ECX, and EDX.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code, unused_unsafe)]
fn cpuid(leaf: u32) -> [u32; 4] {
    // SAFETY: CPUID executes in user mode on every x86-64 processor and accesses no memory. The
    // intrinsic became a safe function after the crate's minimum Rust version.
    let result = unsafe { core::arch::x86_64::__cpuid_count(leaf, 0) };
    [result.eax, result.ebx, result.ecx, result.edx]
}

/// Returns the text of the little-endian bytes of `registers`, as CPUID's vendor and brand
/// strings hold it, without the NULs that pad it or the spaces around it.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn register_text(registers: &[u32]) -> String {
    let bytes: Vec<u8> = registers
        .iter()
        .flat_map(|register| register.to_le_bytes())
        .collect();
    String::from_utf8_lossy(&bytes)
        .trim_end_matches('\0')
        .trim()
        .to_owned()
}

/// Returns what to print after OpenVMM failed a cold boot with `--cpu-profile cpu_profile`, or
/// with its default, `auto`, if `None`, on the CPU `host` with the `hypervisor` backend, where
/// `openvmm` is the OpenVMM executable, quoted for the shell. Returns `None` unless no built-in
/// profile serves the CPU and the profile is `auto`, or `host` on a CPU of a vendor that host
/// profiles do not serve either, and where the CPU is unknown.
pub(super) fn guidance(
    cpu_profile: Option<&str>,
    host: Option<&HostCpu>,
    openvmm: &str,
    hypervisor: &str,
) -> Option<String> {
    let host = host?;
    let catalog = catalog();
    if catalog.iter().any(|profile| profile.serves(host)) {
        return None;
    }
    let host_profiles_serve = HOST_PROFILE_VENDORS.contains(&host.vendor.as_str());
    match cpu_profile {
        None | Some(AUTO_PROFILE) => {}
        Some(HOST_PROFILE) if !host_profiles_serve => {}
        Some(_) => return None,
    }
    let unserved = format!(
        "nvx: no built-in CPU profile serves this host's CPU, {}",
        host.describe()
    );
    let generations = format!(
        "the built-in profiles cover {}.",
        describe_generations(&catalog)
    );
    if !host_profiles_serve {
        return Some(format!(
            "{unserved}, so a cold boot with --cpu-profile auto, the default, fails on it with \
             {PROFILE_HOST_UNKNOWN}; {generations}\n\
             nvx: --cpu-profile {HOST_PROFILE} cannot boot on it either: host CPU profiles serve \
             only Intel and AMD CPUs."
        ));
    }
    Some(
        [
            format!(
                "{unserved}, so --cpu-profile auto, the default, falls back on it to a CPU profile \
                 derived from this host, which OpenVMM warns about with {FALLBACK_MARKER}; \
                 {generations}"
            ),
            "nvx: OpenVMM's error above names the cause of this failure, and says so where the \
             host profile cannot boot; doc/usage.md (\"CPU profiles\") explains a host profile's \
             limits."
                .to_owned(),
            "nvx: Help NVX add a built-in profile for this CPU: run".to_owned(),
            format!(
                "nvx:   {openvmm} --hypervisor {hypervisor} --cpu-fingerprint fingerprint.json"
            ),
            "nvx: and attach fingerprint.json to a CPU profile request:".to_owned(),
            format!("nvx:   {}", host.request_url()),
        ]
        .join("\n"),
    )
}

#[cfg(test)]
mod tests;
