//! Live end-to-end check for [`claw_fleet_core::agy_image::generate_image`] and
//! [`claw_fleet_core::agy_image::edit_image`].
//!
//! `#[ignore]` on purpose: this spawns real `agy -p` turns using the built-in
//! `image-generator` subagent. Nothing in CI should run it. Run manually when
//! the `agy` image path changes:
//!
//! ```text
//! cargo test -p claw-fleet-core --test agy_image_live -- --ignored --nocapture
//! ```
//!
//! Requires a logged-in `agy` binary on the machine.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use claw_fleet_core::agy_image::{self, AgyImageOptions};
use claw_fleet_core::codex_image;

#[test]
#[ignore = "spends real agy image quota; run manually"]
fn generate_edit_and_mark_internal_end_to_end() {
    assert!(
        agy_image::is_available(),
        "agy binary must be installed to run this live test"
    );

    let workspace = tempfile::tempdir().expect("tempdir");
    let ws = workspace.path().to_string_lossy().to_string();

    // ── Round 1: fresh generation ───────────────────────────────────────────
    let gen_started = Instant::now();
    let first = agy_image::generate_image(
        &ws,
        "一只戴草帽的橘猫像素画图标，简洁居中，背景干净。",
        &[],
        &AgyImageOptions::default(),
    )
    .expect("agy_image::generate_image must succeed");
    let gen_elapsed = gen_started.elapsed();

    println!(
        "round 1 ({:.2}s): thread_id={} images={:?}",
        gen_elapsed.as_secs_f64(),
        first.thread_id,
        first.images
    );

    assert!(
        first.thread_id.starts_with(agy_image::HANDLE_PREFIX),
        "thread_id must start with 'agy-', got {:?}",
        first.thread_id
    );
    assert!(
        !first.images.is_empty(),
        "round 1 must produce at least one image, got {first:?}"
    );

    let dir = codex_image::thread_images_dir(&first.thread_id)
        .expect("codex_image::thread_images_dir must resolve agy- handle");
    assert!(
        dir.is_dir(),
        "resolved thread_images_dir must exist: {}",
        dir.display()
    );

    for img in &first.images {
        let path = Path::new(&img.path);
        assert!(path.is_file(), "generated image must exist: {}", img.path);
        let meta = std::fs::metadata(path).expect("stat generated image");
        assert!(
            meta.len() > 1000 && img.bytes > 1000,
            "generated image must be > 1000 bytes, got meta={} reported={}",
            meta.len(),
            img.bytes
        );
        assert!(
            path.starts_with(&dir),
            "generated image {} must sit under thread_images_dir {}",
            img.path,
            dir.display()
        );
    }

    // ── Internal conversation marking ───────────────────────────────────────
    let conv_id = agy_image::conversation_id(&first.thread_id)
        .expect("agy handle must contain conversation_id");
    assert!(
        agy_image::is_internal_conversation(conv_id),
        "conversation {conv_id} must be marked internal so agy_source hides it"
    );

    // ── Round 2: conversational revision in the same thread ─────────────────
    let edit_started = Instant::now();
    let second = agy_image::edit_image(
        &ws,
        &first.thread_id,
        "给它加上一副酷炫的黑色太阳镜，保留原来的橘猫和草帽。",
        &[],
        &AgyImageOptions::default(),
    )
    .expect("agy_image::edit_image must succeed");
    let edit_elapsed = edit_started.elapsed();

    println!(
        "round 2 ({:.2}s): thread_id={} images={:?}",
        edit_elapsed.as_secs_f64(),
        second.thread_id,
        second.images
    );

    assert_eq!(
        second.thread_id, first.thread_id,
        "edit_image must stay in the same conversation"
    );
    assert!(
        !second.images.is_empty(),
        "round 2 must produce at least one new image, got {second:?}"
    );

    let round1_paths: HashSet<&str> = first.images.iter().map(|i| i.path.as_str()).collect();
    let second_dir = codex_image::thread_images_dir(&second.thread_id)
        .expect("thread_images_dir must resolve after edit");

    for img in &second.images {
        let path = Path::new(&img.path);
        assert!(path.is_file(), "edited image must exist: {}", img.path);
        let meta = std::fs::metadata(path).expect("stat edited image");
        assert!(
            meta.len() > 1000 && img.bytes > 1000,
            "edited image must be > 1000 bytes, got meta={} reported={}",
            meta.len(),
            img.bytes
        );
        assert!(
            path.starts_with(&second_dir),
            "edited image {} must sit under {}",
            img.path,
            second_dir.display()
        );
        if round1_paths.contains(img.path.as_str()) {
            println!("note: round 2 overwrote existing file {}", img.path);
        }
    }

    assert!(
        agy_image::is_internal_conversation(conv_id),
        "conversation {conv_id} must remain marked internal after edit"
    );
}
