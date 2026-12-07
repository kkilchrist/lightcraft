//! Browsing a folder of HEIF files (Local) describes each from its header and leaves it unhashed; a
//! browsed photo that joins the library is hashed then, so duplicate detection by content works as it
//! did for a photo hashed at browse time.

use serde_json::{Value, json};

use crate::Session;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lc-browse-heif-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Whether this build decodes HEIF; the tests below say so and stop when it doesn't.
fn heif_built() -> bool {
    let built = lightcraft_codecs::Format::Heif.can_decode();
    if !built {
        lightcraft_testkit::skip!(Input, "built without the codecs' `heif` feature");
    }
    built
}

/// A camera-like HEIF: a grid photo with Exif (camera, capture time) and XMP stored after its picture
/// data, and a thumbnail; `shade` makes the pictures (and so the content) differ.
fn hif(shade: u16) -> Vec<u8> {
    use craft_heif::testdata::{Prop, Spec, build};
    use craft_tiff::{ByteOrder, IfdBuilder, TiffWriter, Value as T, tags as t};
    let mut exif = IfdBuilder::new();
    exif.set(t::DATE_TIME_ORIGINAL, T::Ascii("2026:11:14 09:30:00".into()));
    let mut ifd0 = IfdBuilder::new();
    ifd0.set(t::MAKE, T::Ascii("SONY".into()));
    ifd0.set(t::MODEL, T::Ascii("ILCE-7M5".into()));
    ifd0.set_child(t::EXIF_IFD, exif);
    let exif = TiffWriter::new(ByteOrder::Little, false).write(&[ifd0]).unwrap();
    let xmp = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"3\"/></rdf:RDF></x:xmpmeta>".to_vec();
    let picture = move |x: u32, y: u32| [((x * 7 + y * 13 + u32::from(shade)) % 200 + 30) as u16, 110, 150];
    let thumb = move |x: u32, y: u32| [((x + y + u32::from(shade)) % 200 + 30) as u16, 120, 140];
    build(&Spec { props: vec![Prop::Irot(1)], exif: Some(exif), xmp: Some(xmp), thumbnail: Some(&thumb), ..Spec::new(768, 512, &picture) })
}

/// [`crate::files::header_probe`] over `file` (named `name`), with the bytes it read.
fn header_probe_counting(name: &str, file: &[u8]) -> (Option<Result<crate::media::ProbeInfo, String>>, u64) {
    let mut read = 0u64;
    let r = crate::files::header_probe(name, file.len() as u64, &mut |offset, buf: &mut [u8]| {
        read += buf.len() as u64;
        let at = usize::try_from(offset).unwrap();
        buf.copy_from_slice(&file[at..at + buf.len()]);
        Ok(())
    });
    (r, read)
}

fn hash_of(file: &[u8]) -> String {
    lightcraft_preview::hash_bytes(file).to_string()
}

/// The browse header probe of a HEIF reads under half of it and describes it as the whole-file probe
/// does, without a content hash; the same bytes under another name are left to the whole-file probe.
#[test]
fn a_browsed_heif_is_described_from_part_of_it() {
    if !heif_built() {
        return;
    }
    let file = hif(0);
    let whole = crate::files::probe_bytes("DSC00001.HIF", &file).unwrap();
    assert!(whole.content_hash.is_some() && !whole.meta.camera.is_empty() && whole.captured.is_some() && whole.xmp.is_some());
    let (browsed, read) = header_probe_counting("DSC00001.HIF", &file);
    let browsed = browsed.expect("described from its header").unwrap();
    assert!(read < file.len() as u64 / 2, "read {read} of {} bytes", file.len());
    assert_eq!(browsed.content_hash, None);
    assert_eq!(format!("{browsed:?}"), format!("{:?}", crate::media::ProbeInfo { content_hash: None, ..whole }));
    let (other, read) = header_probe_counting("DSC00001.bin.jpg", &file);
    assert!(other.is_none() && read == 0, "not named as a HEIF: left to the whole-file probe");
}

/// `library.browse` leaves a HEIF unhashed, and Add to My Photos hashes it as it joins the library.
#[test]
fn a_browsed_heif_is_hashed_when_added_to_my_photos() {
    if !heif_built() {
        return;
    }
    let dir = temp_dir("add");
    let file = hif(1);
    std::fs::write(dir.join("DSC00002.HIF"), &file).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.browse", &json!({"path": dir.to_string_lossy()})).unwrap();
    assert_eq!(r["new"], 1, "{r}");
    let p = s.catalog.photos().next().unwrap().clone();
    assert!(p.local && p.content_hash.is_none() && !p.meta.camera.is_empty(), "{p:?}");
    s.execute("photo.addToLibrary", &json!({"ids": [p.id.0]})).unwrap();
    let p = s.catalog.photo(p.id).unwrap();
    assert!(!p.local);
    assert_eq!(p.content_hash, Some(hash_of(&file)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Importing browsed HEIFs into the library finds the one whose content the library has (it stays a
/// browsed photo) and gives the other its hash, in the review scan and in the import alike.
#[test]
fn importing_browsed_heifs_finds_duplicates_by_content() {
    if !heif_built() {
        return;
    }
    let (kept, browsed) = (temp_dir("lib"), temp_dir("card"));
    let (twin, fresh) = (hif(2), hif(3));
    std::fs::write(kept.join("DSC00003.HIF"), &twin).unwrap();
    std::fs::write(browsed.join("DSC00003.HIF"), &twin).unwrap();
    std::fs::write(browsed.join("DSC00004.HIF"), &fresh).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [kept.to_string_lossy()]})).unwrap();
    s.execute("library.browse", &json!({"path": browsed.to_string_lossy()})).unwrap();
    let in_card = |s: &Session| -> Vec<lightcraft_catalog::Photo> {
        s.catalog
            .photos()
            .filter(|p| p.local || matches!(&p.source, lightcraft_catalog::Source::File { path } if path.contains("card")))
            .map(|p| (**p).clone())
            .collect()
    };
    assert!(in_card(&s).iter().all(|p| p.local && p.content_hash.is_none()));

    let paths = [browsed.to_string_lossy().to_string()];
    let review = crate::import::scan(&mut s, &paths);
    let duplicate = |name: &str| review.iter().find(|c| c.name == name).and_then(|c| c.duplicate.clone());
    assert_eq!(duplicate("DSC00003.HIF").as_deref(), Some("content"), "{review:?}");
    assert_eq!(duplicate("DSC00004.HIF"), None, "{review:?}");

    let r: Value = s.execute("library.import", &json!({"paths": paths})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    let photos = in_card(&s);
    let at = |name: &str| photos.iter().find(|p| matches!(&p.source, lightcraft_catalog::Source::File { path } if path.ends_with(name))).unwrap();
    assert!(at("DSC00003.HIF").local, "the library has its content: it stays browsed");
    assert!(!at("DSC00004.HIF").local);
    assert_eq!(at("DSC00004.HIF").content_hash, Some(hash_of(&fresh)));
    let _ = (std::fs::remove_dir_all(&kept), std::fs::remove_dir_all(&browsed));
}

/// A grid thumbnail of a HEIF reads under half of it when the file's own thumbnail covers it, and is
/// the picture loading the whole file gives; a size the thumbnail doesn't cover reads the file whole.
#[test]
fn a_heif_grid_thumbnail_reads_only_its_own_thumbnail() {
    if !heif_built() {
        return;
    }
    let file = hif(4);
    let thumb_edge = 384; // the thumbnail is half the 768 px photo
    for (max_edge, covered) in [(thumb_edge / 2, true), (thumb_edge + 100, false)] {
        let whole = crate::files::load_vec_reduced(file.clone(), max_edge, Default::default()).unwrap();
        let mut read = 0u64;
        let ranged = crate::files::reduced("DSC00005.HIF", file.len() as u64, max_edge, Default::default(), &mut |offset, buf: &mut [u8]| {
            read += buf.len() as u64;
            let at = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&file[at..at + buf.len()]);
            Ok(())
        })
        .unwrap();
        assert_eq!((ranged.0.width, ranged.0.height, ranged.2), (whole.0.width, whole.0.height, whole.2), "max edge {max_edge}");
        assert!(ranged.0.data == whole.0.data, "max edge {max_edge}: the same picture");
        if covered {
            assert!(read < file.len() as u64 / 2, "read {read} of {} bytes", file.len());
        } else {
            assert!(read >= file.len() as u64, "the photo itself is decoded: read whole");
        }
    }
}

/// The browse probe and the grid thumbnail of a HEIF read through whatever opens the file: one that is not on disk is
/// described and thumbnailed as the bytes themselves are, from part of it, and is never looked for on disk.
#[test]
fn a_heif_is_probed_and_thumbnailed_through_any_opener() {
    if !heif_built() {
        return;
    }
    let file = hif(5);
    let path = "mem://DSC00006.HIF";
    let (opener, reads) = crate::files::tests::mem_opener(path, file.clone());

    let probed = crate::files::header_probe_over(opener.clone())(path).expect("described from its header").unwrap();
    let (direct, _) = header_probe_counting(path, &file);
    assert_eq!(format!("{probed:?}"), format!("{:?}", direct.unwrap().unwrap()));
    let read: u64 = reads.lock().unwrap().iter().map(|&(_, len)| len as u64).sum();
    assert!(read < file.len() as u64 / 2, "read {read} of {} bytes", file.len());

    reads.lock().unwrap().clear();
    let max_edge = 192; // the file's own thumbnail (384 px) covers it
    let ranged = crate::files::reduced_loader_over(opener.clone())(path, max_edge, Default::default()).unwrap();
    let whole = crate::files::load_vec_reduced(file.clone(), max_edge, Default::default()).unwrap();
    assert_eq!((ranged.0.width, ranged.0.height, ranged.2), (whole.0.width, whole.0.height, whole.2));
    assert!(ranged.0.data == whole.0.data, "the same picture");
    let read: u64 = reads.lock().unwrap().iter().map(|&(_, len)| len as u64).sum();
    assert!(read < file.len() as u64 / 2, "read {read} of {} bytes", file.len());

    assert!(
        crate::files::header_probe_over(opener.clone())("mem://other.HIF").is_none(),
        "a file the opener can't open is left to the whole-file probe"
    );
    assert!(crate::files::reduced_loader_over(opener)("mem://other.HIF", max_edge, Default::default()).is_err());
}
