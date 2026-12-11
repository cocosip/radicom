//! Dependency-free benchmarks (docs/development-guide.md §3.8).
//!
//! Criterion is not vendored in this workspace's offline cache, so this suite is a
//! plain `harness = false` binary that times the core hot paths with
//! `std::time::Instant` and prints ns/op. Run with `cargo bench -p radicom`
//! (add `--features render` for the frame-render benchmark). It covers the
//! `parse_dataset`, `write_dataset` and `get_frame` rows of the benchmark table;
//! `json_roundtrip` lives in the radicom-json crate and `network_throughput` in
//! radicom-network.
//!
//! Peak RSS is not readable from `std`. Record it outside this binary:
//! `/usr/bin/time -v cargo bench -p radicom --features render` on Linux
//! ("Maximum resident set size") or Task Manager / `Get-Process` on Windows.
//! The 10000x10000 render and PNG cases exist only for that manual run: they are
//! skipped unless `RADICOM_BENCH_LARGE` is set, and their datasets are built once
//! before the timed closure so the case costs no extra per-iteration allocation.

use std::hint::black_box;
use std::time::Instant;

use radicom::io::file::{DicomFile, ReadOptions};
use radicom::io::writer::WriteOptions;
use radicom::model::dataset::Dataset;
use radicom::model::tag::Tag;
use radicom::model::transfer_syntax::syntaxes;
use radicom::model::vr::Vr;
use radicom::pixel::PixelData;
use std::sync::Arc;

/// A `frames`-deep 512×512 16-bit MONOCHROME2 grayscale image with metadata.
fn image_dataset(frames: u32) -> Dataset {
    sized_image_dataset(512, 512, frames)
}

/// [`image_dataset`] at `rows`×`cols`, for the larger throughput cases.
fn sized_image_dataset(rows: u16, cols: u16, frames: u32) -> Dataset {
    let mut ds = Dataset::new();
    // A file needs SOP Class/Instance UIDs to build its meta group.
    ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
    ds.insert_str(
        Tag::SOP_INSTANCE_UID,
        Vr::Ui,
        "1.2.826.0.1.3680043.10.1234.1",
    );
    ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16); // SamplesPerPixel
    ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    ds.insert_value(Tag::ROWS, rows); // Rows
    ds.insert_value(Tag::COLUMNS, cols); // Columns
    ds.insert_value(Tag::BITS_ALLOCATED, 16u16); // BitsAllocated
    ds.insert_value(Tag::BITS_STORED, 12u16); // BitsStored
    ds.insert_value(Tag::HIGH_BIT, 11u16); // HighBit
    ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16); // PixelRepresentation
    ds.insert_str(Tag::PIXEL_SPACING, Vr::Ds, "0.5\\0.5");
    ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "2048"); // WindowCenter
    ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "4096"); // WindowWidth
                                                      // some metadata to give the parser/encoder real work
    for (i, (group, element, vr, value)) in [
        (0x0008u16, 0x0060u16, Vr::Cs, "CT".to_string()),
        (0x0008, 0x0020, Vr::Da, "20260101".to_string()),
        (0x0008, 0x103E, Vr::Lo, "benchmark series".to_string()),
        (0x0010, 0x0010, Vr::Pn, "Doe^John".to_string()),
        (0x0010, 0x0020, Vr::Lo, "PATIENT-0001".to_string()),
        (
            0x0020,
            0x4000,
            Vr::Lt,
            "a fairly long comment used for benchmarking".to_string(),
        ),
    ]
    .iter()
    .enumerate()
    {
        let _ = i;
        ds.insert_str(Tag::new(*group, *element), *vr, value.clone());
    }
    ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, frames.to_string()); // NumberOfFrames

    let pixels = rows as usize * cols as usize * frames as usize;
    let mut bytes = Vec::with_capacity(pixels * 2);
    for i in 0..pixels {
        bytes.extend_from_slice(&((i % 4096) as u16).to_le_bytes());
    }
    ds.insert_or_update(radicom::model::item::DicomItem::Element(
        radicom::model::element::DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(bytes)),
        ),
    ));
    ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
    ds
}

fn time_ops<F: FnMut()>(iters: u32, mut f: F) -> f64 {
    // warm up so the first allocation/page-fault isn't counted
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    start.elapsed().as_nanos() as f64 / iters as f64
}

fn report(name: &str, ns_per_op: f64, iters: u32) {
    println!("{name:<22} {ns_per_op:>12.1} ns/op   ({iters} iters)");
}

fn main() {
    println!("radicom benchmarks (std harness, not criterion)\n");

    // prepare serialized bytes for parse / get_frame benches
    let dataset = image_dataset(1);
    let file = DicomFile::from_dataset(dataset.clone());
    let encoded = file.to_bytes(&WriteOptions::default()).expect("serialize");
    println!(
        "fixture: 512x512x1 16-bit image, {} bytes encoded\n",
        encoded.len()
    );

    // parse_dataset
    let iters = 2_000;
    let ns = time_ops(iters, || {
        let parsed = DicomFile::from_bytes(black_box(&encoded), &ReadOptions::default()).unwrap();
        black_box(parsed);
    });
    report("parse_dataset", ns, iters);

    // write_dataset
    let iters = 2_000;
    let ns = time_ops(iters, || {
        let out = file.to_bytes(&WriteOptions::default()).unwrap();
        black_box(out);
    });
    report("write_dataset", ns, iters);

    // get_frame (uncompressed slicing)
    let iters = 20_000;
    let ns = time_ops(iters, || {
        let mut ds = dataset.clone();
        let pixel = PixelData::from_dataset(&mut ds).unwrap();
        let frame = pixel.get_frame(0).unwrap();
        black_box(frame);
    });
    report("get_frame", ns, iters);

    // render_frame (feature `render`): 16-bit CT frame → BGRA32
    #[cfg(feature = "render")]
    {
        use radicom::render::{DicomImage, PngSink, RawImage, RawImageSink};

        let ds = image_dataset(1);
        let iters = 500;
        let ns = time_ops(iters, || {
            let img = radicom::render::render_frame(black_box(&ds), 0).unwrap();
            black_box(img);
        });
        report("render_frame", ns, iters);

        // Streaming render at 4096x4096: 32 MiB source, 64 MiB BGRA output, so
        // a whole frame stays well under a second and the case covers the real
        // pull path (a 1024x1024 region would skip the bands it does not read).
        // The output buffer is allocated once and reused by every iteration.
        let ds_4096 = sized_image_dataset(4096, 4096, 1);
        let image_4096 = DicomImage::from_dataset(&ds_4096).unwrap();
        let mut out_4096 = RawImage::new(4096, 4096, vec![0u8; 4096 * 4096 * 4]);
        let iters = 20;
        let ns = time_ops(iters, || {
            let mut sink = RawImageSink::new(&mut out_4096);
            image_4096.render_into(&mut sink).unwrap();
        });
        report("render_into_4096", ns, iters);

        // PNG throughput: the streaming encoder rendered into `io::sink()`, so
        // the number is render + deflate with no filesystem in the way.
        let iters = 5;
        let ns = time_ops(iters, || {
            let mut sink = PngSink::new(std::io::sink());
            image_4096.render_into(&mut sink).unwrap();
        });
        report("png_4096", ns, iters);

        // Whole-frame encoder on the 512x512 frame, for comparison with the
        // streaming `PngSink` above.
        let image_512 = radicom::render::render_frame(&ds, 0).unwrap();
        let iters = 50;
        let ns = time_ops(iters, || {
            black_box(image_512.to_png());
        });
        report("to_png_512", ns, iters);

        // 10000x10000 is 200 MB of 16-bit source and a 400 MB BGRA frame: both
        // are built once, and the pair only runs for the manual peak-RSS run.
        // Skip it for a normal `cargo bench` (opt in with RADICOM_BENCH_LARGE=1).
        if std::env::var_os("RADICOM_BENCH_LARGE").is_some() {
            let ds_large = sized_image_dataset(10000, 10000, 1);
            let image_large = DicomImage::from_dataset(&ds_large).unwrap();
            let mut out_large = RawImage::new(10000, 10000, vec![0u8; 10000 * 10000 * 4]);
            let iters = 3;
            let ns = time_ops(iters, || {
                let mut sink = RawImageSink::new(&mut out_large);
                image_large.render_into(&mut sink).unwrap();
            });
            report("render_into_10000", ns, iters);

            // One iteration: a 100 M-pixel deflate is already several seconds.
            let iters = 1;
            let ns = time_ops(iters, || {
                let mut sink = PngSink::new(std::io::sink());
                image_large.render_into(&mut sink).unwrap();
            });
            report("png_10000", ns, iters);
        } else {
            println!("render_into_10000/png_10000 skipped (set RADICOM_BENCH_LARGE=1)");
        }
    }

    // file vs memory parsing of a many-element dataset: the file path must not
    // pay per-element syscalls
    let many = many_element_dataset(800);
    let many_file = DicomFile::from_dataset(many);
    let many_bytes = many_file.to_bytes(&WriteOptions::default()).unwrap();
    let path = std::env::temp_dir().join(format!("radicom-bench-{}.dcm", std::process::id()));
    std::fs::write(&path, &many_bytes).expect("write bench fixture");
    let iters = 300;
    let ns = time_ops(iters, || {
        let opened = DicomFile::open(black_box(&path)).unwrap();
        black_box(opened);
    });
    report("open_800_elements", ns, iters);
    let ns = time_ops(iters, || {
        let parsed =
            DicomFile::from_bytes(black_box(&many_bytes), &ReadOptions::default()).unwrap();
        black_box(parsed);
    });
    report("from_bytes_800", ns, iters);
    let _ = std::fs::remove_file(&path);
}

/// 800 small elements: the shape that exposes per-element parsing overhead.
fn many_element_dataset(count: u16) -> Dataset {
    let mut ds = Dataset::new();
    ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
    ds.insert_str(
        Tag::SOP_INSTANCE_UID,
        Vr::Ui,
        "1.2.826.0.1.3680043.10.1234.5",
    );
    for i in 0..count {
        // an even, unassigned group: 800 distinct tags with no private creator
        // bookkeeping in the way
        ds.insert_str(Tag::new(0x7777, 0x0010 + i), Vr::Lo, format!("value-{i}"));
    }
    ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
    ds
}
