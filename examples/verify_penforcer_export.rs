//! Local, opt-in readback check for a supplied native vehicle workspace.
use duck_workshop::{models, project::Project};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

fn digest(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}
fn inputs(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            inputs(&entry.path(), out);
        } else {
            out.insert(entry.path(), digest(&std::fs::read(entry.path()).unwrap()));
        }
    }
}
fn pages(flags: u32) -> Vec<usize> {
    let base = 512usize << (flags & 15);
    [4, 5, 7, 11, 17, 24, 25, 26, 27]
        .into_iter()
        .zip([1, 3, 15, 63, 127, 1, 1, 1, 1])
        .enumerate()
        .flat_map(|(i, (shift, mask))| {
            std::iter::repeat_n(base << (8 - i), ((flags >> shift) & mask) as usize)
        })
        .collect()
}
fn u16_at(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap()) as usize
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}
fn check_pages(bytes: &[u8], name: &str) -> (usize, Vec<usize>) {
    assert_eq!(&bytes[..4], b"RSC7");
    let system = pages(u32_at(bytes, 8));
    let graphics = pages(u32_at(bytes, 12));
    let size: usize = system.iter().chain(&graphics).sum();
    assert!(size <= 256 * 1024 * 1024);
    assert!(
        system.iter().chain(&graphics).all(|p| *p <= 100_000_000),
        "Oversized page in {name}"
    );
    assert!(system.len() + graphics.len() <= 128);
    println!(
        "{name}: {} system bytes, {} graphics bytes, largest page {} bytes",
        system.iter().sum::<usize>(),
        graphics.iter().sum::<usize>(),
        system.iter().chain(&graphics).max().unwrap()
    );
    (system.iter().sum(), graphics)
}
#[derive(Debug, PartialEq)]
struct Texture {
    dimensions: Vec<u8>,
    format: u32,
    levels: u8,
    pixels: Vec<u8>,
}
fn textures(bytes: &[u8], name: &str) -> BTreeMap<String, Texture> {
    let (sys, gfx_pages) = check_pages(bytes, name);
    let mut data = vec![];
    flate2::read::DeflateDecoder::new(&bytes[16..])
        .read_to_end(&mut data)
        .unwrap();
    assert_eq!(data.len(), sys + gfx_pages.iter().sum::<usize>());
    let ptr = |at: usize| {
        let p = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        if p >= 0x60000000 {
            (p - 0x60000000) as usize + sys
        } else {
            (p - 0x50000000) as usize
        }
    };
    let table = ptr(0x30);
    let mut out = BTreeMap::new();
    for i in 0..u16_at(&data, 0x38) {
        let t = ptr(table + i * 8);
        let at = ptr(t + 0x28);
        let len = data[at..].iter().position(|v| *v == 0).unwrap();
        let name = String::from_utf8(data[at..at + len].to_vec())
            .unwrap()
            .to_ascii_lowercase();
        let format = u32_at(&data, t + 0x58);
        let levels = data[t + 0x5d].max(1);
        let (mut w, mut h, mut stride) = (
            u16_at(&data, t + 0x50),
            u16_at(&data, t + 0x52),
            u16_at(&data, t + 0x56),
        );
        let mut size = 0;
        for _ in 0..levels {
            size += match format {
                0x31545844 | 0x31495441 => w.div_ceil(4) * h.div_ceil(4) * 8,
                0x33545844 | 0x35545844 | 0x32495441 | 0x20374342 => {
                    w.div_ceil(4) * h.div_ceil(4) * 16
                }
                21 | 22 | 32 | 25 | 28 | 50 => stride * h,
                _ => panic!("Unsupported texture format {format:#x}"),
            };
            w = (w / 2).max(1);
            h = (h / 2).max(1);
            stride = (stride / 2).max(1);
        }
        let start = ptr(t + 0x70);
        let mut boundary = sys;
        assert!(
            gfx_pages.iter().any(|page| {
                let contains = start >= boundary && start + size <= boundary + page;
                boundary += page;
                contains
            }),
            "Texture allocation crosses pages: {name}"
        );
        assert!(
            out.insert(
                name,
                Texture {
                    dimensions: data[t + 0x50..t + 0x58].to_vec(),
                    format,
                    levels,
                    pixels: digest(&data[start..start + size])
                }
            )
            .is_none()
        );
    }
    out
}
fn triangles(model: &models::Model, copies: &BTreeMap<String, String>) -> BTreeMap<Vec<u8>, usize> {
    let mut out = BTreeMap::new();
    for mesh in &model.meshes {
        for tri in mesh.indices.as_chunks::<3>().0 {
            let mut key = vec![];
            key.extend(mesh.lod.as_bytes());
            key.push(0);
            if let Some(material) = model.material_info.get(&mesh.material) {
                key.extend(material.shader.as_bytes());
                key.push(0);
                let texture = material.diffuse_texture.to_ascii_lowercase();
                key.extend(copies.get(&texture).unwrap_or(&texture).as_bytes());
                key.push(0);
            }
            for index in tri {
                let index = *index as usize;
                for value in mesh.positions[index] {
                    key.extend(value.to_bits().to_le_bytes());
                }
                for uvs in &mesh.uvs {
                    if let Some(uv) = uvs.get(index) {
                        for value in uv {
                            key.extend(value.to_bits().to_le_bytes());
                        }
                    }
                }
                key.push(mesh.siren_ids.get(index).copied().unwrap_or(0));
                key.push(mesh.vertex_alpha.get(index).copied().unwrap_or(255));
            }
            *out.entry(key).or_insert(0) += 1;
        }
    }
    out
}
fn main() {
    let mut args = std::env::args_os().skip(1);
    let project_path = PathBuf::from(args.next().expect("Project path required"));
    let output_path = PathBuf::from(args.next().expect("Output zip required"));
    let mut original_hashes = BTreeMap::new();
    inputs(project_path.parent().unwrap(), &mut original_hashes);
    let project = Project::from_json(&std::fs::read(&project_path).unwrap()).unwrap();
    let model = project.model.as_ref().unwrap();
    let pattern = &project.session.pattern;
    let source = model.native_source.as_ref().unwrap().parent().unwrap();
    let colors = duck_workshop::lens_colors::colors(pattern);
    println!("Loaded saved project unchanged; selected lens colors: {colors:?}");
    match duck_workshop::lens_colors::export(model, pattern) {
        Ok(bytes) => println!(
            "Shared-material export also succeeded: {} bytes",
            bytes.len()
        ),
        Err(error) => {
            println!("Shared-material export: {error}");
            assert!(!error.contains("100 MB"), "False size limit still reached");
        }
    }
    let bytes = models::lens_model::export(model, pattern).unwrap();
    let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut files = BTreeMap::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let name = file
            .enclosed_name()
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let mut contents = vec![];
        file.read_to_end(&mut contents).unwrap();
        files.insert(name, contents);
    }
    assert_eq!(
        std::str::from_utf8(&files["data/carcols.meta"]).unwrap(),
        pattern.to_xml().unwrap()
    );
    let mut copies = BTreeMap::new();
    let mut model_count = 0;
    for (name, data) in files.iter().filter(|(name, _)| name.ends_with(".yft")) {
        check_pages(data, name);
        models::lens_model::validate_lens_fixups(data).unwrap();
        let original = std::fs::read(source.join(Path::new(name).file_name().unwrap())).unwrap();
        let before = models::parse_rsc7(&original, "yft").unwrap();
        let after = models::parse_rsc7(data, "yft").unwrap();
        for mesh in &after.meshes {
            let Some(material) = after.material_info.get(&mesh.material) else {
                continue;
            };
            let name = material.diffuse_texture.to_ascii_lowercase();
            if !name.starts_with("dw_") {
                continue;
            }
            let original = before
                .meshes
                .iter()
                .find(|m| {
                    m.positions == mesh.positions
                        && m.uvs == mesh.uvs
                        && m.vertex_alpha == mesh.vertex_alpha
                        && m.siren_ids == mesh.siren_ids
                        && m.lod == mesh.lod
                })
                .expect("Split vertex data changed");
            copies.insert(
                name,
                before.material_info[&original.material]
                    .diffuse_texture
                    .to_ascii_lowercase(),
            );
            for tri in mesh.indices.as_chunks::<3>().0 {
                assert!(colors.contains_key(&mesh.siren_ids[tri[0] as usize]));
            }
        }
        assert_eq!(
            triangles(&before, &BTreeMap::new()),
            triangles(&after, &copies),
            "Triangle data changed"
        );
        assert_eq!(
            serde_json::to_string(&before.sirens).unwrap(),
            serde_json::to_string(&after.sirens).unwrap()
        );
        println!(
            "{name}: {} triangles and siren definitions preserved",
            before.triangles()
        );
        model_count += 1;
    }
    assert_eq!(model_count, 2);
    assert!(!copies.is_empty());
    let mut original_texture_count = 0;
    let mut private_texture_count = 0;
    for (name, data) in files.iter().filter(|(name, _)| name.ends_with(".ytd")) {
        let after = textures(data, name);
        let original_path = source.join(Path::new(name).file_name().unwrap());
        if original_path.is_file() {
            let original = textures(&std::fs::read(original_path).unwrap(), "original YTD");
            for (key, value) in original {
                assert_eq!(
                    after.get(&key),
                    Some(&value),
                    "Original texture changed: {key}"
                );
                original_texture_count += 1;
            }
        }
        for key in copies.keys() {
            if after.contains_key(key) {
                private_texture_count += 1;
            }
        }
    }
    assert_eq!(original_texture_count, 167);
    assert_eq!(private_texture_count, copies.len());
    for (path, hash) in &original_hashes {
        assert_eq!(
            digest(&std::fs::read(path).unwrap()),
            *hash,
            "Original changed: {}",
            path.display()
        );
    }
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    std::fs::write(&output_path, bytes).unwrap();
    println!(
        "PASS: {model_count} native models, {original_texture_count} original textures unchanged, {private_texture_count} private textures, exact saved carcols, all {} original inputs unchanged. Export: {}",
        original_hashes.len(),
        output_path.display()
    );
}
