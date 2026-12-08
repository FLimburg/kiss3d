use kiss3d::prelude::*;
use kiss3d::window::{DrmTimings, DrmWindow};
use std::time::{Duration, Instant};

// Shows a rotating cube on a display through DRM/KMS, with no window system (e.g. on a
// console-only Raspberry Pi). Run it from a text console, not from inside a desktop session.
// By default it picks the first `/dev/dri/card*` that can drive a display. Set `DRM_DEVICE`
// (e.g. `/dev/dri/card1`) to use a specific device.
//
// Every 2 seconds it prints the frame rate and where the time went (see `DrmTimings`).
// Set `DRM_SECONDS` to stop after that many seconds, so the display thread also logs its
// summary on exit (with `RUST_LOG=info`).
#[kiss3d::main]
async fn main() {
    env_logger::init();
    let mut window = match std::env::var("DRM_DEVICE") {
        Ok(device) => DrmWindow::new(&device)
            .await
            .unwrap_or_else(|e| panic!("Failed to open {}: {}", device, e)),
        Err(_) => DrmWindow::new_auto()
            .await
            .unwrap_or_else(|e| panic!("Failed to find a DRM device: {}", e)),
    };
    // Shadow mapping dominates the frame time on small GPUs such as the Raspberry Pi 4.
    window.set_shadows_enabled(false);

    let run_for = std::env::var("DRM_SECONDS")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .map(Duration::from_secs_f64);

    let mut camera = OrbitCamera3d::default();
    let mut scene = SceneNode3d::empty();
    scene
        .add_light(Light::point(100.0))
        .set_position(Vec3::new(0.0, 2.0, -2.0));

    let mut c = scene.add_cube(1.0, 1.0, 1.0).set_color(RED);

    // Switches to find where the GPU time goes (set to 1 to enable):
    // - DRM_TONEMAP_NONE: tonemap `None` and no bloom, so the lean HDR resolve runs.
    // - DRM_NO_CUBE: hide the cube, leaving only the per-frame full-screen passes.
    let flag = |name: &str| std::env::var(name).is_ok_and(|v| v == "1");
    if flag("DRM_TONEMAP_NONE") {
        window.set_tonemap(kiss3d::post_processing::Tonemap::None);
        window.set_bloom_enabled(false);
        println!("tonemap None, bloom off (lean resolve)");
    }
    if flag("DRM_NO_CUBE") {
        c.set_visible(false);
        println!("cube hidden");
    }
    let rot = Quat::from_axis_angle(Vec3::Y, 0.014);

    let start = Instant::now();
    let mut report_start = start;
    while window.render_3d(&mut scene, &mut camera).await {
        c.rotate(rot);

        let now = Instant::now();
        if now - report_start >= Duration::from_secs(2) {
            print_report(&window.take_timings(), now - report_start);
            // GPU time per render pass of the last frame (needs timestamp queries).
            if let Some(gpu) = window.render_timings() {
                println!("  last frame: {}", gpu);
            }
            report_start = now;
        }
        if run_for.is_some_and(|limit| now - start >= limit) {
            break;
        }
    }
}

/// One line per period: frame rate, then the average milliseconds per frame of each stage.
fn print_report(t: &DrmTimings, period: Duration) {
    if t.frames == 0 {
        return;
    }
    let ms = |d: Duration, n: u32| d.as_secs_f64() * 1000.0 / n.max(1) as f64;
    let w = &t.worker;
    println!(
        "{:5.1} fps | render {:5.1}  finish {:5.1}  send {:5.1}  begin {:5.1} ms \
         | worker: idle {:5.1}  copy {:5.1}  set_crtc {:5.1} ms ({} shown)",
        t.frames as f64 / period.as_secs_f64(),
        ms(t.render, t.frames),
        ms(t.finish, t.frames),
        ms(t.send, t.frames),
        ms(t.begin, t.frames),
        ms(w.idle, w.frames),
        ms(w.copy, w.frames),
        ms(w.set_crtc, w.frames),
        w.frames,
    );
}
