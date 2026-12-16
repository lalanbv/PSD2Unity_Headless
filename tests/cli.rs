use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ag_psd::psd::{
    BezierKnot, BezierPath, BlendMode, BooleanOperation, Color, FillRule, Layer,
    LayerAdditionalInfo, LayerMaskData, LayerVectorMask, PixelData, PlacedLayer, PlacedLayerType,
    Psd, Rgb, VectorContent, VectorStroke, WriteOptions,
};
use ag_psd::writer::write_psd;
use image::Rgba;
use serde_json::{Value, json};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_psd2ui-headless"))
}

fn json_file(path: impl AsRef<Path>) -> Value {
    let bytes = fs::read(path).unwrap();
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).unwrap()
}

fn success(result: Output) {
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn fixture(path: &Path, children: Vec<Layer>) {
    let psd = Psd {
        width: 16.0,
        height: 12.0,
        children: Some(children.into_iter().rev().collect()),
        ..Default::default()
    };
    fs::write(path, write_psd(&psd, &WriteOptions::default())).unwrap();
}

fn image(name: &str, left: i32, top: i32, width: u32, color: [u8; 4], hidden: bool) -> Layer {
    Layer {
        additional_info: LayerAdditionalInfo {
            name: Some(name.into()),
            ..Default::default()
        },
        left: Some(left.into()),
        top: Some(top.into()),
        image_data: Some(PixelData {
            width,
            height: 2,
            data: color.repeat(2 * width as usize),
        }),
        hidden: Some(hidden),
        ..Default::default()
    }
}

fn group(name: &str, children: Vec<Layer>) -> Layer {
    Layer {
        additional_info: LayerAdditionalInfo {
            name: Some(name.into()),
            ..Default::default()
        },
        children: Some(children.into_iter().rev().collect()),
        ..Default::default()
    }
}

#[test]
fn digest_profiles_keep_visible_references_and_apply_distinct_resource_names() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Screen.PSD");
    fixture(
        &input,
        vec![
            image("Reference5=PNG", 2, 8, 2, [20, 30, 40, 255], false),
            image("Reference6=PNG", 2, 6, 2, [20, 30, 40, 255], true),
            group(
                "RtPanel",
                vec![
                    image("ImgCard=PNG", 4, 1, 2, [40, 30, 20, 255], false),
                    image("Card=PNG", 5, 4, 2, [80, 70, 60, 255], false),
                    image("ImgCard=PNG", 0, 7, 2, [60, 70, 80, 255], false),
                    group(
                        "RtZero",
                        vec![image("ImgAtOrigin=PNG", 0, 0, 2, [10, 10, 10, 255], false)],
                    ),
                    group(
                        "RtEmpty",
                        vec![image("Hidden=PNG", 6, 6, 2, [10, 10, 10, 255], true)],
                    ),
                ],
            ),
            group(
                "BtnTest=Button",
                vec![
                    image("Pressed", 10, 2, 3, [45, 1, 1, 255], true),
                    image("Normal", 10, 2, 3, [90, 1, 1, 255], false),
                ],
            ),
        ],
    );
    for (profile, expected_paths) in [
        (
            "digest-jsxbin",
            ["ImgCard", "Card", "ImgCard (2)", "RtZero/ImgAtOrigin"],
        ),
        (
            "digest-resource-names",
            ["Card", "Card (2)", "Card (3)", "RtZero/AtOrigin"],
        ),
    ] {
        let output = temp.path().join(profile);
        success(
            cli()
                .arg("export")
                .args(["--profile", profile])
                .arg(&input)
                .arg("--out")
                .arg(&output)
                .output()
                .unwrap(),
        );
        let bundle = output.join("Screen");
        let assets = bundle.join("Screen.PSD-assets");
        let tree = json_file(bundle.join("Screen.PSD-structure.json"));
        let children = tree["children"].as_array().unwrap();
        assert_eq!(children.len(), 3);
        assert_eq!(children[0]["name"], "Reference5");
        assert!(assets.join("Reference5.png").is_file());
        assert!(!assets.join("Reference6.png").exists());
        let panel = &children[1];
        assert_eq!(panel["name"], "RtPanel");
        assert_eq!(panel["offset"], json!({"left": 4, "top": 1}));
        assert_eq!(panel["size"], json!({"width": 3, "height": 5}));
        let rows = panel["children"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["name"], "ImgCard");
        assert_eq!(rows[2]["name"], "ImgCard");
        for (index, path) in expected_paths.iter().enumerate() {
            let relative = format!("RtPanel/{path}");
            let node = if index < 3 {
                &rows[index]
            } else {
                &rows[index]["children"][0]
            };
            assert_eq!(node["relativePath"], relative);
            assert!(assets.join(format!("{relative}.png")).is_file());
        }
        assert!(rows[3].get("offset").is_none());
        assert!(rows[3].get("size").is_none());
        assert_eq!(
            children[2]["options"]["buttonStates"],
            json!(["pressed", "normal"])
        );
        assert_eq!(
            image::open(assets.join("BtnTest--pressed.png"))
                .unwrap()
                .into_rgba8()
                .get_pixel(0, 0),
            &Rgba([45, 1, 1, 255])
        );
        assert_eq!(
            fs::read(&input).unwrap(),
            fs::read(bundle.join("Screen.PSD")).unwrap()
        );
        let manifest = json_file(bundle.join("export-manifest.json"));
        assert_eq!(manifest["profile"], profile);
        assert_eq!(manifest["validation"]["photoshop"], "not-run");
    }
}

#[test]
fn button_source_names_bind_the_right_pixels_and_preserve_legacy_states() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("States.psd");
    let red = [90, 1, 1, 255];
    let blue = [1, 1, 90, 255];
    let mut pressed = group(
        "Pressed",
        vec![image("c_btn_blue--pressed=PNG", 2, 3, 3, blue, false)],
    );
    pressed.hidden = Some(true);
    fixture(
        &source,
        vec![group(
            "RtPanel",
            vec![
                group(
                    "BtnGrab=Button",
                    vec![
                        group(
                            "Normal",
                            vec![
                                image("Img素材=PNG", 2, 3, 3, red, false),
                                image("Hidden=PNG", 2, 3, 3, blue, true),
                            ],
                        ),
                        pressed,
                        group(
                            "Highlighted",
                            vec![
                                image("Composite1=PNG", 2, 3, 3, red, false),
                                image("Composite2=PNG", 2, 3, 3, blue, false),
                            ],
                        ),
                        image("Disabled", 2, 3, 3, blue, true),
                    ],
                ),
                group(
                    "BtnSend=Button",
                    vec![group(
                        "Normal",
                        vec![image("Img素材=PNG", 2, 3, 3, blue, false)],
                    )],
                ),
            ],
        )],
    );
    for profile in ["project-safe", "digest-resource-names", "digest-jsxbin"] {
        let out = temp.path().join(profile);
        success(
            cli()
                .args(["export", "--profile", profile, "--out"])
                .arg(&out)
                .arg(&source)
                .output()
                .unwrap(),
        );
        let bundle = out.join("States");
        let tree = json_file(bundle.join("States.psd-structure.json"));
        let assets = bundle.join("States.psd-assets");
        let buttons = tree["children"][0]["children"].as_array().unwrap();
        let grab = &buttons[0];
        assert_eq!(grab["name"], "BtnGrab");
        assert_eq!(grab["relativePath"], "RtPanel/BtnGrab");
        assert_eq!(
            grab["options"]["buttonStates"],
            json!(["normal", "pressed", "highlighted", "disabled"])
        );
        let read_pixel = |path: &str| image::open(assets.join(path)).unwrap().into_rgba8()[(0, 0)];
        if profile == "digest-jsxbin" {
            assert!(grab["options"].get("buttonStatePaths").is_none());
            assert_eq!(read_pixel("RtPanel/BtnGrab--normal.png"), Rgba(red));
            assert_eq!(read_pixel("RtPanel/BtnSend--normal.png"), Rgba(blue));
            continue;
        }
        assert_eq!(
            grab["options"]["buttonStatePaths"],
            json!({
                "normal": "RtPanel/BtnGrab/normal/素材.png",
                "pressed": "RtPanel/BtnGrab/pressed/c_btn_blue--pressed.png",
                "highlighted": "RtPanel/BtnGrab--highlighted.png",
                "disabled": "RtPanel/BtnGrab--disabled.png"
            })
        );
        assert_eq!(
            buttons[1]["options"]["buttonStatePaths"]["normal"],
            "RtPanel/BtnSend/normal/素材.png"
        );
        for (file, expected) in [
            ("RtPanel/BtnGrab/normal/素材.png", red),
            ("RtPanel/BtnGrab/pressed/c_btn_blue--pressed.png", blue),
            ("RtPanel/BtnGrab--highlighted.png", red),
            ("RtPanel/BtnGrab--disabled.png", blue),
            ("RtPanel/BtnSend/normal/素材.png", blue),
        ] {
            assert_eq!(read_pixel(file), Rgba(expected), "{file}");
        }
        assert!(!assets.join("RtPanel/BtnGrab--normal.png").exists());
    }
}

#[test]
fn in_place_button_rename_preserves_only_matching_sprite_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("States.psd");
    fixture(
        &source,
        vec![group(
            "BtnGrab=Button",
            vec![
                group(
                    "Normal",
                    vec![image("c_btn_red=PNG", 2, 3, 3, [90, 1, 1, 255], false)],
                ),
                group(
                    "Pressed",
                    vec![image("c_btn_blue=PNG", 2, 3, 3, [1, 1, 90, 255], false)],
                ),
            ],
        )],
    );
    let export = |profile| {
        success(
            cli()
                .args(["export", "--profile", profile])
                .arg(&source)
                .output()
                .unwrap(),
        );
    };
    export("digest-jsxbin");
    let bundle = temp.path().join("States");
    let assets = bundle.join("States.psd-assets");
    let guid = b"guid: 0123456789abcdef0123456789abcdef\n";
    fs::write(assets.join("BtnGrab--normal.png.meta"), guid).unwrap();
    fs::write(assets.join("BtnGrab--pressed.png.meta"), b"guid: different").unwrap();
    fs::write(assets.join("BtnGrab--pressed.png"), b"different bytes").unwrap();
    for _ in 0..2 {
        export("digest-resource-names");
        assert_eq!(
            fs::read(assets.join("BtnGrab/normal/c_btn_red.png.meta")).unwrap(),
            guid
        );
        assert!(assets.join("BtnGrab/pressed/c_btn_blue.png").is_file());
        assert!(!assets.join("BtnGrab/pressed/c_btn_blue.png.meta").exists());
        assert!(!assets.join("BtnGrab--normal.png").exists());
        assert!(!assets.join("BtnGrab--normal.png.meta").exists());
        assert!(!bundle.join(".psd2ui-publish").exists());
    }
}

#[test]
fn digest_matches_button_state_file_conflicts_and_stops_unsafe_exports() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Collision.psd");
    let uneven = temp.path().join("Uneven.psd");
    let jpeg = temp.path().join("Photo.psd");
    let out = temp.path().join("out");
    fixture(
        &input,
        vec![
            image(
                "ImgBtnAction--Normal=PNG",
                2,
                1,
                2,
                [55, 55, 55, 255],
                false,
            ),
            group(
                "BtnAction=Button",
                vec![image("Normal", 4, 2, 2, [88, 88, 88, 255], false)],
            ),
        ],
    );
    fixture(
        &uneven,
        vec![group(
            "BtnAction=Button",
            vec![
                image("Normal", 4, 2, 2, [88, 88, 88, 255], false),
                image("Pressed", 3, 2, 4, [44, 44, 44, 255], true),
            ],
        )],
    );
    fixture(
        &jpeg,
        vec![image("ImgPhoto=JPG:12", 2, 1, 2, [55, 55, 55, 255], false)],
    );
    let result = cli()
        .args(["export", "--profile", "digest-resource-names", "--out"])
        .arg(&out)
        .args([&input, &uneven, &jpeg])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let tree = json_file(out.join("Collision/Collision.psd-structure.json"));
    assert_eq!(tree["children"][1]["relativePath"], "BtnAction (2)");
    assert!(
        out.join("Collision/Collision.psd-assets/BtnAction (2)--normal.png")
            .is_file()
    );
    let report = json_file(out.join("batch-report.json"));
    assert_eq!(report["succeeded"], 1);
    assert_eq!(report["failed"], 2);
    assert!(
        report["entries"][1]["error"]
            .as_str()
            .unwrap()
            .contains("按钮状态边界不一致")
    );
    assert!(
        report["entries"][2]["error"]
            .as_str()
            .unwrap()
            .contains("Photoshop JPEG")
    );
    assert!(!out.join("Uneven").exists());
    assert!(!out.join("Photo").exists());

    let blocked = temp.path().join("blocked");
    let result = cli()
        .args([
            "export",
            "--profile",
            "digest-jsxbin",
            "--exclude",
            "BtnAction=Button",
            "--out",
        ])
        .arg(&blocked)
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(!blocked.exists());
}

#[test]
fn drop_combines_pixel_alpha_with_fill_and_layer_opacity() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Overlay.psd");
    let mut overlay = image("ImgOverlay=PNG", 2, 3, 2, [26, 50, 110, 201], false);
    overlay.opacity = Some(200.0 / 255.0);
    overlay.additional_info.fill_opacity = Some(127.0 / 255.0);
    fixture(&input, vec![overlay]);
    let source = fs::read(&input).unwrap();

    success(cli().arg(&input).output().unwrap());

    let sprite = image::open(temp.path().join("Overlay.psd-assets/Overlay.png"))
        .unwrap()
        .into_rgba8();
    assert_eq!(sprite.dimensions(), (2, 2));
    assert!(
        sprite
            .pixels()
            .all(|pixel| *pixel == Rgba([26, 50, 110, 79]))
    );
    assert_eq!(fs::read(&input).unwrap(), source);
}

fn pixel_mask(left: i32, top: i32, values: [u8; 4]) -> LayerMaskData {
    LayerMaskData {
        left: Some(left.into()),
        top: Some(top.into()),
        image_data: Some(PixelData {
            width: 2,
            height: 2,
            data: values
                .into_iter()
                .flat_map(|value| [value, value, value, 255])
                .collect(),
        }),
        ..Default::default()
    }
}

#[test]
fn pixel_masks_keep_rgb_and_apply_coverage_before_trimming() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Masks.psd");
    let mut clipped = image("ImgClipped=PNG", 3, 4, 4, [26, 50, 110, 201], false);
    clipped.opacity = Some(200.0 / 255.0);
    clipped.additional_info.fill_opacity = Some(127.0 / 255.0);
    clipped.additional_info.mask = Some(LayerMaskData {
        position_relative_to_layer: Some(true),
        ..pixel_mask(4, 4, [255, 128, 64, 0])
    });
    let mut density = image("ImgDensity=PNG", 2, 6, 4, [30, 40, 50, 255], false);
    density.additional_info.mask = Some(LayerMaskData {
        default_color: Some(255.0),
        user_mask_density: Some(128.0 / 255.0),
        ..pixel_mask(3, 6, [0, 128, 255, 0])
    });
    let mut disabled = image("ImgDisabled=PNG", 1, 8, 2, [70, 80, 90, 100], false);
    disabled.additional_info.mask = Some(LayerMaskData {
        disabled: Some(true),
        ..pixel_mask(1, 8, [0; 4])
    });
    fixture(
        &input,
        vec![group("Panel", vec![clipped, density, disabled])],
    );
    let original = fs::read(&input).unwrap();

    for profile in ["project-safe", "digest-resource-names"] {
        let out = temp.path().join(profile);
        success(
            cli()
                .args(["export", "--profile", profile, "--out"])
                .arg(&out)
                .arg(&input)
                .output()
                .unwrap(),
        );
        let output = out.join("Masks");
        let tree = json_file(output.join("Masks.psd-structure.json"));
        let first = &tree["children"][0]["children"][0];
        assert_eq!(first["offset"], json!({"left": 4, "top": 4}));
        assert_eq!(first["size"], json!({"width": 2, "height": 2}));
        let sprite = |name| {
            image::open(output.join("Masks.psd-assets/Panel").join(name))
                .unwrap()
                .into_rgba8()
        };
        let clipped = sprite("Clipped.png");
        assert_eq!(clipped.dimensions(), (2, 2));
        assert_eq!(
            clipped.into_raw(),
            [79, 39, 20, 0].map(|alpha| [26, 50, 110, alpha]).concat()
        );
        let density = sprite("Density.png");
        assert_eq!(density.dimensions(), (4, 2));
        assert_eq!(
            density.into_raw(),
            [255, 127, 191, 255, 255, 255, 127, 255]
                .map(|alpha| [30, 40, 50, alpha])
                .concat()
        );
        assert_eq!(
            sprite("Disabled.png").into_raw(),
            [70, 80, 90, 100].repeat(4)
        );
        assert_eq!(fs::read(output.join("Masks.psd")).unwrap(), original);
    }

    let unsupported = temp.path().join("Feathered.psd");
    let mut layer = image("ImgFeathered=PNG", 2, 2, 2, [30, 40, 50, 255], false);
    layer.additional_info.mask = Some(LayerMaskData {
        user_mask_feather: Some(2.0),
        ..pixel_mask(2, 2, [0, 255, 255, 0])
    });
    fixture(&unsupported, vec![layer]);
    let result = cli().arg("export").arg(&unsupported).output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("羽化"));
    assert!(!temp.path().join("Feathered").exists());
}

#[test]
fn project_safe_exports_visible_marked_references_and_single_layer_buttons() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Screen.psd");
    let layer = |name, hidden| image(name, 2, 3, 2, [20, 30, 40, 255], hidden);
    let mut button = layer("BtnClaim=Button[anchor:lt,pivot:lt]", false);
    button.additional_info.mask = Some(pixel_mask(2, 3, [0, 255, 255, 0]));
    fixture(
        &input,
        vec![group(
            "Panel",
            vec![
                button,
                layer("BtnClaim--normal=PNG", false),
                group(
                    "List",
                    vec![
                        layer("ImgItem=PNG", false),
                        layer("Reference1=PNG", false),
                        layer("Reference2=PNG", true),
                        layer("Reference3", false),
                    ],
                ),
            ],
        )],
    );

    let out = temp.path().join("out");
    let result = cli()
        .args(["export", "--profile", "project-safe", "--out"])
        .arg(&out)
        .arg(&input)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    success(result);
    assert!(!stderr.contains("Reference1"));
    assert!(!stderr.contains("Reference2"));
    assert!(stderr.contains("Panel/List/Reference3") && stderr.contains("缺少导出标记"));
    let bundle = out.join("Screen");
    let structure = json_file(bundle.join("Screen.psd-structure.json"));
    let button = &structure["children"][0]["children"][0];
    assert_eq!(button["type"], "button");
    assert_eq!(button["options"]["buttonStates"], json!(["normal"]));
    assert_eq!(
        button["options"]["anchor"],
        json!({"x": "left", "y": "top"})
    );
    let sprites = bundle.join("Screen.psd-assets/Panel");
    let normal = image::open(sprites.join("BtnClaim--normal.png"))
        .unwrap()
        .into_rgba8();
    assert_eq!(
        normal.into_raw(),
        [0, 255, 255, 0].map(|alpha| [20, 30, 40, alpha]).concat()
    );
    assert!(sprites.join("BtnClaim--normal (2).png").is_file());
    let reference = sprites.join("List/Reference1.png");
    assert!(reference.is_file());
    assert!(!sprites.join("List/Reference2.png").exists());
    assert!(!sprites.join("List/Reference3.png").exists());
    let manifest = json_file(bundle.join("export-manifest.json"));
    let stats = &manifest["details"]["digest"];
    assert_eq!(stats["buttonStates"], 1);
    assert!(
        stats["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "skipped_reference"
                && item["layer"] == "Panel/List/Reference3")
    );

    let included = temp.path().join("included");
    success(
        cli()
            .args([
                "export",
                "--profile",
                "project-safe",
                "--include-references",
                "--out",
            ])
            .arg(&included)
            .arg(&input)
            .output()
            .unwrap(),
    );
    assert_eq!(
        json_file(included.join("Screen/Screen.psd-structure.json")),
        structure
    );
    assert_eq!(
        fs::read(included.join("Screen/Screen.psd-assets/Panel/List/Reference1.png")).unwrap(),
        fs::read(reference).unwrap()
    );
}

#[test]
fn smart_object_cache_requires_project_safe_opt_in_and_visible_pixels() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Placed.psd");
    let placed = |name, color| {
        let mut layer = image(name, 4, 5, 2, color, false);
        layer.additional_info.placed_layer = Some(PlacedLayer {
            id: "12345678-1234-1234-1234-123456789abc".into(),
            layer_type: Some(PlacedLayerType::Raster),
            transform: vec![4.0, 5.0, 6.0, 5.0, 6.0, 7.0, 4.0, 7.0],
            ..Default::default()
        });
        layer
    };
    fixture(&input, vec![placed("ImgCached=PNG", [18, 36, 54, 220])]);
    let original = fs::read(&input).unwrap();
    let result = cli()
        .args(["export", "--profile", "project-safe"])
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("--use-smart-object-cache"));
    assert!(!temp.path().join("Placed").exists());

    let result = cli()
        .args(["export", "--use-smart-object-cache"])
        .arg(&input)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    success(result);
    assert!(stderr.contains("ImgCached=PNG") && stderr.contains("已使用 PSD 内保存"));
    let output = temp.path().join("Placed");
    let cached = image::open(output.join("Placed.psd-assets/Cached.png"))
        .unwrap()
        .into_rgba8();
    assert_eq!(cached.dimensions(), (2, 2));
    assert_eq!(cached.into_raw(), [18, 36, 54, 220].repeat(4));
    assert_eq!(fs::read(output.join("Placed.psd")).unwrap(), original);

    let out = temp.path().join("auto");
    success(
        cli()
            .args(["export", "--out"])
            .arg(&out)
            .arg(&input)
            .output()
            .unwrap(),
    );
    let manifest = json_file(out.join("Placed/export-manifest.json"));
    assert_eq!(manifest["profile"], "project-complete");
    assert!(manifest["details"]["compatibilityFallback"].is_string());

    let result = cli()
        .args([
            "export",
            "--profile",
            "digest-resource-names",
            "--use-smart-object-cache",
        ])
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    let empty = temp.path().join("Empty.psd");
    let mut multiply = placed("ImgMultiply=PNG", [20, 30, 40, 255]);
    multiply.blend_mode = Some(BlendMode::Multiply);
    fixture(
        &empty,
        vec![placed("ImgEmpty=PNG", [18, 36, 54, 0]), multiply],
    );
    let result = cli()
        .args([
            "export",
            "--profile",
            "project-safe",
            "--use-smart-object-cache",
        ])
        .arg(&empty)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("ImgEmpty=PNG") && line.contains("像素缓存"))
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("ImgMultiply=PNG") && line.contains("混合模式"))
    );
    assert!(!temp.path().join("Empty").exists());
}

#[test]
fn dropped_solid_shape_uses_saved_pixels_at_canvas_coordinates() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Shape.psd");
    let mut layer = solid_shape("ImgTile=PNG", [26, 50, 110, 201], false);
    layer.opacity = Some(200.0 / 255.0);
    fixture(&input, vec![layer]);
    let original = fs::read(&input).unwrap();

    success(cli().arg("drop").arg(temp.path()).output().unwrap());

    let shape = json_file(temp.path().join("Shape.psd-structure.json"));
    assert_eq!(shape["children"][0]["offset"], json!({"left": 0, "top": 3}));
    let sprite = image::open(temp.path().join("Shape.psd-assets/Tile.png"))
        .unwrap()
        .into_rgba8();
    assert_eq!(sprite.dimensions(), (3, 2));
    assert_eq!(sprite.into_raw(), [26, 50, 110, 158].repeat(6));
    let manifest = json_file(temp.path().join("export-manifest.json"));
    assert_eq!(manifest["profile"], "project-complete");
    assert_eq!(manifest["validation"]["photoshop"], "not-run");
    assert!(
        manifest["details"]["digest"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "vector_shape_cache" && item["layer"] == "ImgTile=PNG")
    );
    assert_eq!(fs::read(input).unwrap(), original);
}

#[test]
fn rejected_shape_caches_fail_only_their_own_psd() {
    let temp = tempfile::tempdir().unwrap();
    let rejected = temp.path().join("Complex.psd");
    let valid = temp.path().join("Simple.psd");
    let mut malformed = solid_shape("ImgMalformed=PNG", [26, 50, 110, 201], false);
    malformed
        .additional_info
        .vector_mask
        .as_mut()
        .unwrap()
        .paths[0]
        .knots
        .clear();
    fixture(
        &rejected,
        vec![
            solid_shape("ImgStroke=PNG", [26, 50, 110, 201], true),
            solid_shape("ImgWrongColor=PNG", [30, 55, 120, 201], false),
            solid_shape("ImgEmpty=PNG", [26, 50, 110, 0], false),
            malformed,
        ],
    );
    fixture(
        &valid,
        vec![solid_shape("ImgGood=PNG", [26, 50, 110, 201], false)],
    );
    let output = temp.path().join("output");
    let result = cli()
        .args(["export", "--offline", "--out"])
        .arg(&output)
        .arg(temp.path())
        .output()
        .unwrap();

    assert_eq!(result.status.code(), Some(1));
    let report = json_file(output.join("batch-report.json"));
    assert_eq!(report["failed"], 1, "{report:#}");
    assert_eq!(report["succeeded"], 1, "{report:#}");
    let error = report["entries"][0]["error"].as_str().unwrap();
    assert!(
        error.contains("ImgStroke=PNG") && error.contains("关闭矢量描边"),
        "{error}"
    );
    assert!(
        error.contains("ImgWrongColor=PNG") && error.contains("与填充颜色不一致"),
        "{error}"
    );
    assert!(
        error.contains("ImgEmpty=PNG") && error.contains("没有可见像素"),
        "{error}"
    );
    assert!(
        error.contains("ImgMalformed=PNG") && error.contains("矢量子路径没有锚点"),
        "{error}"
    );
    assert!(!output.join("Complex").exists());
    assert!(output.join("Simple/Simple.psd-assets/Good.png").is_file());
}

#[cfg(windows)]
#[test]
fn photoshop_is_skipped_when_another_layer_has_a_structural_error() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Mixed.psd");
    let output = temp.path().join("output");
    let mut native = solid_shape("ImgStroke=PNG", [26, 50, 110, 201], true);
    native.additional_info.id = Some(7.0);
    fixture(
        &input,
        vec![
            native,
            group(
                "BtnWarp=Button",
                vec![image("Pressed", 1, 1, 2, [21, 32, 45, 255], false)],
            ),
        ],
    );
    let result = cli()
        .args([
            "export",
            "--profile",
            "project-complete",
            "--photoshop",
            "--out",
        ])
        .arg(&output)
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let report = json_file(output.join("batch-report.json"));
    let error = report["entries"][0]["error"].as_str().unwrap();
    assert!(
        error.contains("ImgStroke=PNG") && error.contains("关闭矢量描边"),
        "{error}"
    );
    assert!(error.contains("按钮缺少 Normal 状态"), "{error}");
    assert!(!error.contains("Photoshop 回退失败"), "{error}");
    assert!(!output.join("Mixed").exists());
}

fn solid_shape(name: &str, cache: [u8; 4], stroke_enabled: bool) -> Layer {
    let mut layer = image(name, -1, 3, 4, cache, false);
    let corners = [(-1.0, 3.0), (3.0, 3.0), (3.0, 5.0), (-1.0, 5.0)];
    layer.additional_info.vector_mask = Some(LayerVectorMask {
        paths: vec![BezierPath {
            open: false,
            operation: Some(BooleanOperation::Combine),
            knots: corners
                .into_iter()
                .map(|(x, y)| BezierKnot {
                    linked: false,
                    points: [x / 16.0, y / 12.0].repeat(3),
                })
                .collect(),
            fill_rule: FillRule::EvenOdd,
        }],
        ..Default::default()
    });
    layer.additional_info.vector_fill = Some(VectorContent::Color(Color::Rgb(Rgb {
        r: 26.0,
        g: 50.0,
        b: 110.0,
    })));
    layer.additional_info.vector_stroke = Some(VectorStroke {
        stroke_enabled: Some(stroke_enabled),
        fill_enabled: Some(true),
        ..Default::default()
    });
    layer
}

#[test]
fn original_digest_reports_multiple_layer_errors_in_one_run() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Invalid.psd");
    let out = temp.path().join("out");
    let pixel = |name, hidden| image(name, 2, 2, 2, [40, 60, 80, 255], hidden);
    let mut multiply = pixel("Overlay", false);
    multiply.blend_mode = Some(BlendMode::Multiply);
    multiply.additional_info.fill_opacity = Some(0.5);
    fixture(
        &input,
        vec![group(
            "RtPopup",
            vec![
                group("RtAction", vec![pixel("BtnDispatch=Button", false)]),
                group("ImgStack=PNG", vec![multiply, pixel("Base", false)]),
                pixel("BtnHidden=Button", true),
                group(
                    "BtnStates=Button",
                    vec![
                        pixel("Pressed", false),
                        pixel("PRESSED", true),
                        pixel("Label", false),
                    ],
                ),
                pixel("BtnClose=Button", false),
            ],
        )],
    );

    let result = cli()
        .args(["export", "--profile", "digest-jsxbin", "--out"])
        .arg(&out)
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let report = json_file(out.join("batch-report.json"));
    let errors = report["entries"][0]["error"].as_str().unwrap();
    for (path, message) in [
        ("RtPopup/RtAction/BtnDispatch=Button", "=Button 必须是图组"),
        ("RtPopup/ImgStack=PNG/Overlay", "混合模式"),
        ("RtPopup/BtnStates=Button/PRESSED", "重复按钮状态"),
        ("RtPopup/BtnStates=Button/Label", "非状态图层"),
        ("RtPopup/BtnStates=Button", "按钮缺少 Normal 状态"),
        ("RtPopup/BtnClose=Button", "=Button 必须是图组"),
    ] {
        assert!(
            errors
                .lines()
                .any(|line| line.contains(&format!("{path:?}")) && line.contains(message)),
            "{path}: {errors}"
        );
    }
    assert!(!errors.contains("BtnHidden"));
    assert!(String::from_utf8_lossy(&result.stderr).contains(errors));
    assert!(!out.join("Invalid").exists());
}

#[test]
fn resource_names_digest_exports_single_layer_buttons_without_overwriting_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("SingleButton.psd");
    let out = temp.path().join("out");
    fixture(
        &input,
        vec![group(
            "Panel",
            vec![
                image(
                    "BtnLegacy=Button[anchor:lt,pivot:lt]",
                    8,
                    9,
                    2,
                    [24, 146, 220, 255],
                    false,
                ),
                image("BtnLegacy--normal=PNG", 5, 6, 2, [200, 58, 42, 255], false),
            ],
        )],
    );

    success(
        cli()
            .args(["export", "--profile", "digest-resource-names", "--out"])
            .arg(&out)
            .arg(&input)
            .output()
            .unwrap(),
    );
    let bundle = out.join("SingleButton");
    let structure = json_file(bundle.join("SingleButton.psd-structure.json"));
    let nodes = structure["children"][0]["children"].as_array().unwrap();
    let button = &nodes[0];
    assert_eq!(button["name"], "BtnLegacy");
    assert_eq!(button["type"], "button");
    assert_eq!(button["offset"], json!({"left": 8, "top": 9}));
    assert_eq!(button["options"]["buttonStates"], json!(["normal"]));
    assert!(button["options"]["buttonStatePaths"].is_null());
    assert_eq!(nodes[1]["relativePath"], "Panel/BtnLegacy--normal (2)");
    let assets = bundle.join("SingleButton.psd-assets/Panel");
    let pixel = |filename| image::open(assets.join(filename)).unwrap().into_rgba8()[(0, 0)].0;
    assert_eq!(pixel("BtnLegacy--normal.png"), [24, 146, 220, 255]);
    assert_eq!(pixel("BtnLegacy--normal (2).png"), [200, 58, 42, 255]);
}

#[test]
fn verify_distinguishes_structure_pixels_inventory_and_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let reference = temp.path().join("reference");
    let assets = reference.join("Demo.psd-assets");
    fs::create_dir_all(&assets).unwrap();
    let source = reference.join("Demo.psd");
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 2, 1, 2, [8, 9, 10, 255], false)],
    );
    let structure = json!({
        "type": "root", "options": {}, "size": {"width": 16, "height": 12}, "children": [
            {"name": "ImgBadge", "type": "png", "options": {}, "offset": {"left": 2, "top": 1},
             "size": {"width": 2, "height": 2}, "relativePath": "ImgBadge", "children": []}
        ]
    });
    fs::write(
        reference.join("Demo.psd-structure.json"),
        serde_json::to_vec_pretty(&structure).unwrap(),
    )
    .unwrap();
    let expected = image::RgbaImage::from_pixel(2, 2, Rgba([8, 9, 10, 255]));
    expected.save(assets.join("ImgBadge.png")).unwrap();
    let out = temp.path().join("out");
    success(
        cli()
            .args(["export", "--profile", "digest-jsxbin", "--out"])
            .arg(&out)
            .arg(&source)
            .output()
            .unwrap(),
    );
    let candidate = out.join("Demo");
    let verify = |args: &[&str]| {
        cli()
            .args(["verify", "--reference"])
            .arg(&source)
            .arg("--candidate")
            .arg(candidate.join("Demo.psd"))
            .args(args)
            .output()
            .unwrap()
    };
    let rejects = |result: Output, message: &str| {
        assert_eq!(result.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(message),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    success(verify(&[]));
    rejects(verify(&["--bytes"]), "JSON 文件字节不同");
    fs::copy(
        candidate.join("Demo.psd-structure.json"),
        reference.join("Demo.psd-structure.json"),
    )
    .unwrap();
    let cutout = candidate.join("Demo.psd-assets/ImgBadge.png");
    fs::copy(&cutout, assets.join("ImgBadge.png")).unwrap();
    success(verify(&["--bytes"]));
    fs::write(candidate.join("Demo.psd-assets/stale.png"), b"stale").unwrap();
    rejects(verify(&[]), "多余或大小写不符的切图");
    fs::remove_file(candidate.join("Demo.psd-assets/stale.png")).unwrap();
    fs::remove_file(&cutout).unwrap();
    rejects(verify(&[]), "缺少切图");
    image::RgbaImage::from_pixel(2, 2, Rgba([8, 9, 11, 255]))
        .save(&cutout)
        .unwrap();
    rejects(verify(&[]), "RGBA 像素不同");
    let mut wrong = structure;
    wrong["children"][0]["offset"]["top"] = json!(9);
    fs::write(candidate.join("Demo.psd-structure.json"), wrong.to_string()).unwrap();
    rejects(verify(&[]), "offset.top");
    fs::write(candidate.join("Demo.psd"), b"not the same file").unwrap();
    rejects(verify(&[]), "源 PSD 字节不同");
}

#[test]
fn single_export_keeps_geometry_order_and_hidden_button_state() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("页面.psd");
    let output = temp.path().join("export");
    fixture(
        &input,
        vec![
            image("Reference1=PNG", 2, 8, 2, [20, 30, 40, 255], false),
            group(
                "RtPanel",
                vec![
                    group(
                        "BtnOkay=Button",
                        vec![
                            image("Pressed", 1, 0, 3, [0, 0, 255, 255], true),
                            image("Normal", 0, 0, 3, [255, 0, 0, 255], false),
                        ],
                    ),
                    group(
                        "ImgStack=PNG",
                        vec![
                            image("Overlay", 2, 4, 2, [90, 255, 0, 255], false),
                            image("Base", 1, 4, 3, [0, 0, 120, 255], false),
                        ],
                    ),
                    image(
                        "ImgRowAvatarArray=PNG[anchor:lt,pivot:cm]",
                        0,
                        9,
                        2,
                        [1, 2, 3, 255],
                        false,
                    ),
                    image("ImgPhoto=JPG:12", 3, 7, 3, [45, 90, 105, 128], false),
                ],
            ),
        ],
    );
    success(
        cli()
            .arg("export")
            .arg(&input)
            .args(["--exclude", "Reference1=PNG"])
            .arg("--out")
            .arg(&output)
            .output()
            .unwrap(),
    );
    let bundle = output.join("页面");
    let tree = json_file(bundle.join("页面.psd-structure.json"));
    let panel = &tree["children"][0];
    let assets = bundle.join("页面.psd-assets/RtPanel");
    assert_eq!(tree["children"].as_array().unwrap().len(), 1);
    assert_eq!(panel["offset"], json!({"left": 0, "top": 0}));
    assert_eq!(panel["size"], json!({"width": 6, "height": 11}));
    assert_eq!(
        panel["children"][0]["options"]["buttonStates"],
        json!(["pressed", "normal"])
    );
    assert_eq!(
        panel["children"][2]["relativePath"],
        "RtPanel/RowAvatarArray"
    );
    assert_eq!(panel["children"][3]["options"]["jpgQuality"], 12);
    assert!(assets.join("Photo.jpg").is_file());
    assert!(assets.join("RowAvatarArray.png").is_file());
    assert!(!bundle.join("页面.psd-assets/Reference1.png").exists());
    assert!(!bundle.join("页面.psd-fonts.txt").exists());
    let pressed = image::open(assets.join("BtnOkay--pressed.png"))
        .unwrap()
        .into_rgba8();
    assert_eq!(pressed.dimensions(), (4, 2));
    assert_eq!(*pressed.get_pixel(0, 0), Rgba([0, 0, 0, 0]));
    assert_eq!(*pressed.get_pixel(1, 0), Rgba([0, 0, 255, 255]));
    let stack = image::open(assets.join("Stack.png")).unwrap().into_rgba8();
    assert_eq!(*stack.get_pixel(0, 0), Rgba([0, 0, 120, 255]));
    assert_eq!(*stack.get_pixel(1, 0), Rgba([90, 255, 0, 255]));
    assert_eq!(
        fs::read(&input).unwrap(),
        fs::read(bundle.join("页面.psd")).unwrap()
    );
}

#[test]
fn explicit_batch_numbers_collisions_and_keeps_successful_packages() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("inputs");
    let nested = input.join("nested");
    fs::create_dir_all(&nested).unwrap();
    for dir in [&input, &nested] {
        fixture(
            &dir.join("Screen.psd"),
            vec![image("ImgCard=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    fixture(
        &input.join("Collision.psd"),
        vec![
            image("ImgCard=PNG", 0, 0, 3, [5, 5, 5, 255], false),
            image("card=PNG", 2, 0, 3, [7, 7, 7, 255], false),
        ],
    );
    fs::write(nested.join("truncated.psd"), b"8BPS").unwrap();
    let out = temp.path().join("out");
    let run = || {
        cli()
            .arg("export")
            .arg(&input)
            .arg(nested.join("Screen.psd"))
            .arg("--recursive")
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap()
    };
    assert_eq!(run().status.code(), Some(1));
    assert!(out.join("Screen/Screen.psd").is_file());
    assert!(out.join("Screen (2)/Screen.psd").is_file());
    let collision = out.join("Collision/Collision.psd-assets");
    assert!(collision.join("Card.png").is_file());
    assert!(collision.join("card (2).png").is_file());
    assert!(!out.join("truncated").exists());
    let wrapped = json_file(out.join("Screen/Screen.psd-structure.json"));
    assert_eq!(wrapped["children"][0]["name"], "PsdCanvas");
    assert_eq!(
        wrapped["children"][0]["children"][0]["relativePath"],
        "Card"
    );
    assert!(out.join("Screen/Screen.psd-assets/Card.png").is_file());
    let report_path = out.join("batch-report.json");
    let report = json_file(&report_path);
    assert_eq!(report["succeeded"], 3);
    assert_eq!(report["failed"], 1);
    assert!(fs::read_dir(&out).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        name == ".psd2ui-run" || !name.to_string_lossy().starts_with(".psd2ui-")
    }));
    assert_eq!(run().status.code(), Some(2));
    assert_eq!(json_file(report_path), report);
}

#[test]
fn mixed_project_format_export_keeps_legacy_groups_and_binds_new_components() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("Manual.psd");
    let new = temp.path().join("Generated.psd");
    fixture(
        &old,
        vec![group(
            "Legacy",
            vec![image("legacy=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        )],
    );
    fixture(
        &new,
        vec![group(
            "PanelBountyTask",
            vec![
                group(
                    "SVBountyList=ScrollView",
                    vec![group(
                        "Viewport",
                        vec![group(
                            "Content",
                            vec![
                                group(
                                    "WidgetBountyTaskItem",
                                    vec![image("ImgCard=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
                                ),
                                image("Reference1=PNG", 12, 3, 3, [30, 40, 50, 255], false),
                            ],
                        )],
                    )],
                ),
                group(
                    "RtBountyTab=Toggle",
                    vec![
                        image("ImgIcon=PNG", 2, 8, 3, [8, 9, 10, 255], false),
                        image(
                            "ImgIconSelectedOutline=PNG",
                            2,
                            8,
                            3,
                            [110, 120, 130, 255],
                            true,
                        ),
                    ],
                ),
            ],
        )],
    );
    let history_assets = temp.path().join("History.psd-assets");
    fs::create_dir(&history_assets).unwrap();
    let untagged = history_assets.join("Unmarked.psd");
    fixture(
        &untagged,
        vec![
            image("OldLayer", 2, 3, 3, [8, 9, 10, 255], false),
            image("Reference1=PNG", 12, 3, 3, [30, 40, 50, 255], false),
            image("Reference2", 12, 6, 3, [30, 40, 50, 255], false),
        ],
    );
    let original = [fs::read(&old).unwrap(), fs::read(&new).unwrap()];
    let out = temp.path().join("mixed");
    success(
        cli()
            .args(["export", "--recursive", "--offline", "--out"])
            .arg(&out)
            .arg(temp.path())
            .output()
            .unwrap(),
    );
    let old_doc = json_file(out.join("Manual/Manual.psd-structure.json"));
    assert_eq!(old_doc["children"][0]["name"], "Legacy");
    assert!(old_doc["options"]["psdCoordinates"].is_null());
    let untagged_doc = json_file(out.join("Unmarked/Unmarked.psd-structure.json"));
    assert_eq!(untagged_doc["options"]["psdCoordinates"], true);
    assert_eq!(untagged_doc["children"][0]["name"], "OldLayer");
    let legacy_assets = out.join("Unmarked/Unmarked.psd-assets");
    assert!(legacy_assets.join("OldLayer.png").is_file());
    assert!(legacy_assets.join("Reference1.png").is_file());
    assert!(!legacy_assets.join("Reference2.png").exists());
    let new_doc = json_file(out.join("Generated/Generated.psd-structure.json"));
    assert_eq!(new_doc["options"]["psdCoordinates"], true);
    let children = new_doc["children"][0]["children"].as_array().unwrap();
    let list = children
        .iter()
        .find(|n| n["name"] == "SVBountyList")
        .unwrap();
    assert_eq!(list["options"]["uiComponent"], "scrollView");
    assert_eq!(
        list["options"]["scrollLayout"],
        json!({"columns": 2, "stepX": 10, "stepY": 2, "direction": "horizontal"})
    );
    let viewport = &list["children"][0];
    assert_eq!(viewport["size"]["width"], 13);
    let content = viewport["children"][0]["children"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert!(
        content
            .iter()
            .any(|node| node["name"] == "WidgetBountyTaskItem")
    );
    let reference = content
        .iter()
        .find(|node| node["name"] == "Reference1")
        .unwrap();
    let path = reference["relativePath"].as_str().unwrap();
    assert!(
        out.join("Generated/Generated.psd-assets")
            .join(format!("{path}.png"))
            .is_file()
    );
    let tab = children
        .iter()
        .find(|n| n["name"] == "RtBountyTab")
        .unwrap();
    assert_eq!(tab["options"]["uiComponent"], "toggle");
    assert!(
        tab["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["options"]["hiddenState"] == true)
    );
    assert_eq!(fs::read(&old).unwrap(), original[0]);
    assert_eq!(fs::read(&new).unwrap(), original[1]);
}

#[test]
fn dropped_single_psd_exports_beside_source_with_digest_names() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("页面 一.PSD");
    let nested = temp.path().join("其他页面");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("Nested.psd"), b"outside this directory").unwrap();
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
    );
    let bytes = fs::read(&source).unwrap();

    success(cli().arg(&source).output().unwrap());

    assert_eq!(fs::read(&source).unwrap(), bytes);
    assert!(temp.path().join("页面 一.PSD-structure.json").is_file());
    assert!(temp.path().join("页面 一.PSD-assets/Badge.png").is_file());
    assert!(!temp.path().join("页面 一").exists());
    let manifest = json_file(temp.path().join("export-manifest.json"));
    assert_eq!(manifest["profile"], "digest-resource-names");
}

#[test]
fn dropped_directory_moves_every_direct_psd_and_its_unity_meta() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("批量 导出");
    let nested = input.join("子目录");
    fs::create_dir_all(&nested).unwrap();
    let sources = [input.join("页面 一.PSD"), input.join("页面 二.psd")];
    for source in &sources {
        fixture(
            source,
            vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    let bytes = sources.each_ref().map(|source| fs::read(source).unwrap());
    fs::write(input.join("页面 一.PSD.meta"), b"guid: original").unwrap();
    fs::write(nested.join("Nested.psd"), b"outside this directory").unwrap();

    success(cli().args([&input, &sources[0]]).output().unwrap());

    let moved = [
        input.join("页面 一/页面 一.PSD"),
        input.join("页面 二/页面 二.psd"),
    ];
    for ((source, destination), bytes) in sources.iter().zip(&moved).zip(bytes) {
        assert!(!source.exists());
        assert_eq!(fs::read(destination).unwrap(), bytes);
    }
    assert!(!input.join("页面 一.PSD.meta").exists());
    assert_eq!(
        fs::read(input.join("页面 一/页面 一.PSD.meta")).unwrap(),
        b"guid: original"
    );
    assert!(input.join("页面 一/页面 一.PSD-assets/Badge.png").is_file());
    assert!(input.join("页面 二/页面 二.psd-structure.json").is_file());
    assert!(nested.join("Nested.psd").is_file());
    assert!(!nested.join("export-manifest.json").exists());

    success(cli().arg("drop").arg(&moved[1]).output().unwrap());
    assert!(!input.join("页面 二/页面 二").exists());
    assert!(moved[1].is_file());
}

#[test]
fn dropped_file_replaces_a_verified_copy_and_leaves_unselected_psds() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Screen.psd");
    let sibling = temp.path().join("Other.psd");
    for path in [&source, &sibling] {
        fixture(
            path,
            vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    success(cli().arg("export").arg(&source).output().unwrap());
    let target = temp.path().join("Screen");
    let asset_meta = target.join("Screen.psd-assets/Badge.png.meta");
    fs::write(&asset_meta, b"guid: previous slice").unwrap();
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 4, 3, 3, [18, 19, 20, 255], false)],
    );
    let original = fs::read(&source).unwrap();

    success(cli().arg(&source).output().unwrap());

    assert!(!source.exists());
    assert_eq!(fs::read(target.join("Screen.psd")).unwrap(), original);
    assert_eq!(fs::read(asset_meta).unwrap(), b"guid: previous slice");
    assert!(json_file(target.join("export-manifest.json"))["copiedFrom"].is_null());
    assert!(sibling.is_file());
    assert!(!temp.path().join("Other").exists());
}

#[test]
fn dropped_batch_keeps_conflicting_and_invalid_psds_and_moves_valid_ones() {
    let temp = tempfile::tempdir().unwrap();
    let conflict = temp.path().join("Conflict.psd");
    let corrupt = temp.path().join("Corrupt.psd");
    let valid = temp.path().join("Valid.psd");
    for source in [&conflict, &valid] {
        fixture(
            source,
            vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    fs::write(&corrupt, b"8BPS").unwrap();
    let directory = temp.path().join("Conflict");
    fs::create_dir(&directory).unwrap();
    let existing = directory.join("Conflict.psd");
    fs::copy(&conflict, &existing).unwrap();
    let original = fs::read(&conflict).unwrap();

    let result = cli().args([&conflict, &corrupt, &valid]).output().unwrap();

    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("未确认归属的 PSD"));
    assert_eq!(fs::read(&conflict).unwrap(), original);
    assert_eq!(fs::read(existing).unwrap(), original);
    assert!(!directory.join("export-manifest.json").exists());
    assert_eq!(fs::read(corrupt).unwrap(), b"8BPS");
    assert!(!temp.path().join("Corrupt").exists());
    assert!(!valid.exists());
    assert!(temp.path().join("Valid/Valid.psd-structure.json").is_file());
}

#[cfg(windows)]
#[test]
fn dropped_file_rolls_back_publication_if_unity_metadata_is_locked() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Screen.psd");
    let source_meta = temp.path().join("Screen.psd.meta");
    fs::write(temp.path().join("Other.psd"), b"second PSD").unwrap();
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
    );
    success(cli().arg("export").arg(&source).output().unwrap());
    let bundle = temp.path().join("Screen");
    let previous_paths = [
        bundle.join("Screen.psd"),
        bundle.join("Screen.psd-structure.json"),
        bundle.join("Screen.psd-assets/Badge.png"),
        bundle.join("export-manifest.json"),
    ];
    let previous = previous_paths
        .each_ref()
        .map(|path| fs::read(path).unwrap());
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 4, 3, 3, [18, 19, 20, 255], false)],
    );
    let original = fs::read(&source).unwrap();
    fs::write(&source_meta, b"guid: original").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&source_meta)
        .unwrap();
    let run = || cli().arg(&source).output().unwrap();

    let result = run();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("Screen.psd.meta"));
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(source_meta.is_file());
    assert!(!bundle.join(".psd2ui-publish").exists());
    assert_eq!(
        previous_paths
            .each_ref()
            .map(|path| fs::read(path).unwrap()),
        previous
    );

    drop(lock);
    success(run());
    assert!(!source.exists());
    assert!(!source_meta.exists());
    assert_eq!(fs::read(&previous_paths[0]).unwrap(), original);
    assert_eq!(
        fs::read(bundle.join("Screen.psd.meta")).unwrap(),
        b"guid: original"
    );
}

#[test]
fn default_export_creates_and_refreshes_each_same_named_directory() {
    let temp = tempfile::tempdir().unwrap();
    let flat = temp.path().join("第一页.PSD");
    let ready = temp.path().join("独立页面");
    fs::create_dir(&ready).unwrap();
    let ready_psd = ready.join("独立页面.psd");
    for source in [&flat, &ready_psd] {
        fixture(
            source,
            vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    fs::write(ready.join("独立页面.png"), b"preview").unwrap();
    fs::write(ready.join("素材来源.csv"), b"original ledger").unwrap();
    let ready_bytes = fs::read(&ready_psd).unwrap();
    let export = || {
        cli()
            .args([
                "export",
                "--recursive",
                "--profile",
                "digest-resource-names",
            ])
            .arg(temp.path())
            .output()
            .unwrap()
    };
    success(export());

    let bundle = temp.path().join("第一页");
    let copy = bundle.join("第一页.PSD");
    let assets = bundle.join("第一页.PSD-assets");
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&flat).unwrap());
    assert!(bundle.join("第一页.PSD-structure.json").is_file());
    assert!(assets.join("Badge.png").is_file());
    assert!(ready.join("独立页面.psd-structure.json").is_file());
    assert!(!ready.join("独立页面").exists());
    success(
        cli()
            .args(["export", "--profile", "digest-resource-names"])
            .arg(&copy)
            .output()
            .unwrap(),
    );
    let manifest = json_file(bundle.join("export-manifest.json"));
    assert_eq!(
        manifest["copiedFrom"],
        json!(fs::canonicalize(&flat).unwrap())
    );
    fs::write(assets.join("Badge.png.meta"), b"guid: existing").unwrap();
    fs::write(assets.join("Old.png"), b"previous slice").unwrap();
    fs::write(bundle.join("第一页.PSD-fonts.txt"), b"previous font").unwrap();
    fixture(
        &flat,
        vec![image("ImgBadge=PNG", 4, 3, 3, [18, 19, 20, 255], false)],
    );

    let result = export();
    assert!(String::from_utf8_lossy(&result.stdout).contains("2/2 成功"));
    success(result);
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&flat).unwrap());
    assert_eq!(fs::read(&ready_psd).unwrap(), ready_bytes);
    assert_eq!(fs::read(ready.join("独立页面.png")).unwrap(), b"preview");
    assert_eq!(
        fs::read(ready.join("素材来源.csv")).unwrap(),
        b"original ledger"
    );
    assert_eq!(
        fs::read(assets.join("Badge.png.meta")).unwrap(),
        b"guid: existing"
    );
    assert!(!assets.join("Old.png").exists());
    assert!(!bundle.join("第一页.PSD-fonts.txt").exists());
    assert!(!bundle.join(".psd2ui-publish").exists());

    let out = temp.path().join("archive");
    success(
        cli()
            .args(["export", "--recursive", "--out"])
            .arg(&out)
            .arg(temp.path())
            .output()
            .unwrap(),
    );
    assert_eq!(json_file(out.join("batch-report.json"))["succeeded"], 2);
    assert!(out.join("独立页面/独立页面.psd").is_file());
}

#[test]
fn default_batch_protects_conflicting_psd_and_continues_after_failures() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Screen.psd");
    let destination = temp.path().join("Screen");
    let good = temp.path().join("Good.psd");
    let corrupt = temp.path().join("Corrupt.psd");
    fs::create_dir(&destination).unwrap();
    let existing = destination.join("Screen.psd");
    fixture(
        &existing,
        vec![image("ImgOriginal=PNG", 2, 3, 3, [7, 8, 9, 255], false)],
    );
    let original = fs::read(&existing).unwrap();
    fs::copy(&existing, &input).unwrap();
    success(cli().arg("export").arg(&input).output().unwrap());
    let manifest = destination.join("export-manifest.json");
    let previous = fs::read(&manifest).unwrap();
    assert!(json_file(&manifest)["copiedFrom"].is_null());
    for source in [&input, &good] {
        fixture(
            source,
            vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
        );
    }
    fs::write(&corrupt, b"8BPS").unwrap();
    let result = cli()
        .arg("export")
        .args([&input, &corrupt, &good])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("已有内容不同的 PSD"));
    assert_eq!(fs::read(&existing).unwrap(), original);
    assert_eq!(fs::read(&manifest).unwrap(), previous);
    assert!(!temp.path().join("Corrupt").exists());
    assert!(temp.path().join("Good/Good.psd-structure.json").is_file());
}

#[cfg(windows)]
#[test]
fn in_place_publication_restores_products_after_rename_failure() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("Screen");
    fs::create_dir(&bundle).unwrap();
    let source = bundle.join("Screen.psd");
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 2, 3, 3, [8, 9, 10, 255], false)],
    );
    let export = || cli().arg("export").arg(&source).output().unwrap();
    success(export());
    let structure = bundle.join("Screen.psd-structure.json");
    let sprite = bundle.join("Screen.psd-assets/Badge.png");
    let manifest = bundle.join("export-manifest.json");
    let previous = [&structure, &sprite, &manifest].map(|path| fs::read(path).unwrap());
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&structure)
        .unwrap();
    fixture(
        &source,
        vec![image("ImgBadge=PNG", 3, 3, 3, [8, 19, 10, 255], false)],
    );
    let result = export();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("备份旧导出产物"));
    assert_eq!(
        [&structure, &sprite, &manifest].map(|path| fs::read(path).unwrap()),
        previous
    );
    assert!(!bundle.join(".psd2ui-publish").exists());
    drop(locked);
    success(export());
    assert_ne!(fs::read(sprite).unwrap(), previous[1]);
}

#[test]
fn incomplete_composite_is_not_published_and_interrupted_batches_are_not_rescanned() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Original.psd");
    let corrupt = temp.path().join("MissingComposite.psd");
    fixture(
        &input,
        vec![image("ImgBadge=PNG", 2, 2, 3, [6, 7, 8, 255], false)],
    );
    let bytes = fs::read(&input).unwrap();
    let mut cursor = 26;
    for _ in 0..3 {
        let length = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
        cursor += 4 + length as usize;
    }
    fs::write(&corrupt, &bytes[..cursor]).unwrap();
    let interrupted = temp.path().join("old-interrupted");
    fs::create_dir(&interrupted).unwrap();
    fs::write(interrupted.join(".psd2ui-run"), "0.1.1\n").unwrap();
    fs::copy(&input, interrupted.join("Unexpected.psd")).unwrap();
    let output = temp.path().join("out");
    let result = cli()
        .arg("export")
        .arg(temp.path())
        .arg("--recursive")
        .arg("--out")
        .arg(&output)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let report = json_file(output.join("batch-report.json"));
    assert_eq!(report["succeeded"], 1);
    assert_eq!(report["failed"], 1);
    assert!(
        report["entries"][0]["error"]
            .as_str()
            .unwrap()
            .contains("内嵌合成图")
    );
    assert!(!output.join("MissingComposite").exists());
    assert!(!output.join("Unexpected").exists());
    assert_eq!(
        fs::read(output.join("Original/Original.psd")).unwrap(),
        bytes
    );
    assert_eq!(fs::read(&input).unwrap(), bytes);
}

#[test]
fn competing_runs_cannot_overwrite_the_same_output_directory() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("Screen.psd");
    fixture(
        &input,
        vec![image("ImgBadge=PNG", 2, 2, 3, [6, 7, 8, 255], false)],
    );
    let out = temp.path().join("out");
    let start = || {
        cli()
            .arg("export")
            .arg(&input)
            .arg("--out")
            .arg(&out)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut first = start();
    let mut second = start();
    let mut statuses = [first.wait().unwrap().code(), second.wait().unwrap().code()];
    statuses.sort();
    assert_eq!(statuses, [Some(0), Some(2)]);
    assert_eq!(json_file(out.join("batch-report.json"))["succeeded"], 1);
    assert_eq!(
        fs::read(input).unwrap(),
        fs::read(out.join("Screen/Screen.psd")).unwrap()
    );
}

#[test]
#[ignore = "需设置 PSD2UI_TEST_PHOTOCRAFT，安装微软雅黑和 Arial"]
fn photocraft_preserves_portrait_and_custom_canvas_per_input() {
    let executable = std::env::var_os("PSD2UI_TEST_PHOTOCRAFT").unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let temporary = tempfile::tempdir().unwrap();
    let out = temporary.path().join("output");
    let specs = [
        ("Portrait", json!({"orientation": "portrait"}), 1080, 1920),
        ("Wide", json!({"width": 2340, "height": 1080}), 2340, 1080),
        ("Square", json!({"width": 768, "height": 768}), 768, 768),
    ];
    let mut command = cli();
    command.args(["build", "--profile", "project-complete"]);
    for (name, canvas, width, height) in &specs {
        let file = temporary.path().join(format!("{name}.layout.json"));
        let layout = json!({"version": 1, "canvas":canvas, "layers":[{
            "kind":"group", "name":"Panel", "children":[
                {"kind":"image","name":"ImgNormal=PNG","asset":"assets/Normal.png","x":width-160,"y":height-80},
                {"kind":"group","name":"text","children":[{"kind":"text","name":"UInputCode=Text",
                    "x":width-140,"y":height-50,"text":"确认","font":"MicrosoftYaHei","size":24,"color":"#FFFFFF"}]}
            ]
        }]});
        fs::write(&file, serde_json::to_vec(&layout).unwrap()).unwrap();
        command.arg(file);
    }
    success(
        command
            .arg("--asset-root")
            .arg(&examples)
            .arg("--photocraft")
            .arg(&executable)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap(),
    );
    for (name, _, width, height) in specs {
        let dir = out.join(name);
        let manifest = json_file(dir.join("export-manifest.json"));
        let json = json_file(dir.join(format!("{name}.psd-structure.json")));
        assert_eq!(json["size"], json!({"width":width, "height":height}));
        assert_eq!(json["options"]["psdCoordinates"], true);
        assert_eq!(
            manifest["details"]["writer"]["canvas"],
            json!({"width":width,"height":height,"resolution":72})
        );
        assert_eq!(manifest["details"]["digest"]["textLayers"], 1);
        let input = &json["children"][0]["children"][0]["children"][0];
        assert_eq!(input["name"], "UInputCode");
        assert_eq!(input["type"], "text");
        assert_eq!(
            image::image_dimensions(dir.join(format!("{name}.png"))).unwrap(),
            (width, height)
        );
    }
}

#[test]
#[ignore = "需设置 PSD2UI_TEST_PHOTOCRAFT，安装微软雅黑和 Arial"]
fn photocraft_batch_builds_editable_psd_and_skips_invalid_layout() {
    let executable = std::env::var_os("PSD2UI_TEST_PHOTOCRAFT").unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let temporary = tempfile::tempdir().unwrap();
    let missing_asset = temporary.path().join("bad.layout.json");
    let mut bad = json_file(examples.join("Demo.layout.json"));
    bad["layers"][0]["children"][0]["asset"] = json!("../Panel.png");
    fs::write(&missing_asset, serde_json::to_vec(&bad).unwrap()).unwrap();
    let other = temporary.path().join("Demo.layout.json");
    fs::copy(examples.join("Demo.layout.json"), &other).unwrap();
    let output = temporary.path().join("build");
    let run = cli()
        .arg("build")
        .arg(&missing_asset)
        .arg(examples.join("Demo.layout.json"))
        .arg(&other)
        .arg("--photocraft")
        .arg(&executable)
        .arg("--asset-root")
        .arg(&examples)
        .arg("--out")
        .arg(&output)
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report = json_file(output.join("batch-report.json"));
    assert_eq!(
        report["succeeded"],
        2,
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(report["failed"], 1);
    assert!(
        report["entries"][0]["error"]
            .as_str()
            .unwrap()
            .contains("相对路径")
    );
    assert!(!output.join("bad").exists());
    assert!(output.join("Demo (2)/Demo.psd").exists());
    let bundle = output.join("Demo");
    let manifest = json_file(bundle.join("export-manifest.json"));
    assert_eq!(manifest["details"]["digest"]["textLayers"], 3);
    assert_eq!(manifest["details"]["digest"]["buttonStates"], 2);
    assert_eq!(manifest["details"]["writer"]["fullCanvasContentLayers"], 7);
    assert_eq!(
        manifest["details"]["writer"]["tyshAndPixelsPreserved"],
        true
    );
    assert!(
        bundle
            .join("Demo.psd-assets/RtDemoPanel/DemoPanel.png")
            .is_file()
    );
    assert!(!bundle.join("Demo.psd-assets/Reference1.png").exists());
    let preview = image::open(bundle.join("Demo.png")).unwrap().into_rgba8();
    assert_eq!(preview.dimensions(), (1920, 1080));
    assert_eq!(preview.get_pixel(0, 0)[3], 0);

    let original = bundle.join("Demo.psd");
    let inspected = Command::new(&executable)
        .arg("info")
        .arg(&original)
        .output()
        .unwrap();
    assert!(inspected.status.success());
    let inspected: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    let text_layer = &inspected["layers"][1]["children"][1]["children"][1];
    assert_eq!(text_layer["name"], "TxtTitle=Text");
    assert_eq!(text_layer["text"]["text"], "离线生成示例");
    let id = text_layer["id"].as_u64().unwrap();
    let edited = temporary.path().join("edited.psd");
    success(
        Command::new(&executable)
            .arg("run")
            .arg(&original)
            .arg("--no-gpu")
            .args(["--cmd", "type.edit", "--params"])
            .arg(json!({"layer": id, "text": "重新编辑"}).to_string())
            .arg("--out")
            .arg(&edited)
            .output()
            .unwrap(),
    );
    let edited_output = temporary.path().join("edited-out");
    success(
        cli()
            .arg("export")
            .arg(&edited)
            .arg("--out")
            .arg(&edited_output)
            .output()
            .unwrap(),
    );
    let tree = json_file(edited_output.join("edited/edited.psd-structure.json"));
    assert!(tree.to_string().contains("重新编辑"));
}

#[test]
#[ignore = "需设置铁匠铺历史包 PSD2UI_TEST_HISTORICAL_PSD 和 Photoshop 基准包 PSD2UI_TEST_DIGEST_PSD"]
fn real_historical_smith_bundle_matches_pixels_and_text() {
    let input = PathBuf::from(std::env::var_os("PSD2UI_TEST_HISTORICAL_PSD").unwrap());
    let digest_reference = PathBuf::from(std::env::var_os("PSD2UI_TEST_DIGEST_PSD").unwrap());
    let filename = input.file_name().unwrap().to_str().unwrap();
    let stem = input.file_stem().unwrap().to_str().unwrap();
    let old = input.parent().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("out");
    // Match the historical project-safe export's explicit preview-layer exclusion.
    success(
        cli()
            .args([
                "export",
                "--profile",
                "project-safe",
                "--exclude",
                "PanelBlacksmith/RtWorkshop/Reference1=PNG",
            ])
            .arg(&input)
            .arg("--out")
            .arg(&output)
            .output()
            .unwrap(),
    );
    let new = output.join(stem);
    let root_name = format!("{filename}-structure.json");
    let old_tree = json_file(old.join(&root_name));
    let new_tree = json_file(new.join(root_name));
    let (mut old_nodes, mut new_nodes) = (BTreeMap::new(), BTreeMap::new());
    flatten(&old_tree, "", &mut old_nodes);
    flatten(&new_tree, "", &mut new_nodes);
    let asset_root = format!("{filename}-assets");
    let mut counts = [0; 3];
    for (path, node) in new_nodes {
        let old_node = old_nodes[&path];
        match node["type"].as_str().unwrap() {
            "text" => {
                for key in ["textSize", "opacity"] {
                    assert_eq!(
                        node["options"][key].as_f64(),
                        old_node["options"][key].as_f64(),
                        "{path} {key}"
                    );
                }
                for key in ["textContents", "textColor", "textFont"] {
                    assert_eq!(
                        node["options"][key], old_node["options"][key],
                        "{path} {key}"
                    );
                }
                counts[0] += 1;
            }
            "png" => {
                equal_geometry(node, old_node, &path);
                same_png(&asset_root, old, &new, old_node, node, ".png");
                let relative = node["relativePath"].as_str().unwrap();
                let (_, basename) = relative.rsplit_once('/').unwrap();
                let name = node["name"].as_str().unwrap();
                assert_eq!(basename, name.strip_prefix("Img").unwrap_or(name));
                counts[1] += 1;
            }
            "button" => {
                equal_geometry(node, old_node, &path);
                for state in node["options"]["buttonStates"].as_array().unwrap() {
                    same_png(
                        &asset_root,
                        old,
                        &new,
                        old_node,
                        node,
                        &format!("--{}.png", state.as_str().unwrap()),
                    );
                    counts[2] += 1;
                }
            }
            _ => {}
        }
        if node["type"] == "text" {
            equal_geometry(node, old_node, &path);
        }
    }
    assert_eq!(counts, [24, 53, 5]);
    let digest = directory.path().join("digest-jsxbin");
    success(
        cli()
            .args(["export", "--profile", "digest-jsxbin", "--out"])
            .arg(&digest)
            .arg(&input)
            .output()
            .unwrap(),
    );
    let result = cli()
        .args(["verify", "--reference"])
        .arg(&digest_reference)
        .arg("--candidate")
        .arg(digest.join(stem).join(filename))
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("59 张切图"),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    success(result);
}

fn flatten<'data>(node: &'data Value, path: &str, nodes: &mut BTreeMap<String, &'data Value>) {
    if let Some(children) = node["children"].as_array() {
        for child in children {
            let child_path = format!("{path}/{}", child["name"].as_str().unwrap());
            assert!(nodes.insert(child_path.clone(), child).is_none());
            flatten(child, &child_path, nodes);
        }
    }
}

fn equal_geometry(node: &Value, old: &Value, path: &str) {
    for key in ["offset", "size"] {
        assert_eq!(node[key], old[key], "{path} {key}");
    }
}

fn same_png(
    asset_root: &str,
    old: &Path,
    new: &Path,
    old_node: &Value,
    new_node: &Value,
    suffix: &str,
) {
    let previous = old.join(asset_root).join(format!(
        "{}{suffix}",
        old_node["relativePath"].as_str().unwrap()
    ));
    let current = new.join(asset_root).join(format!(
        "{}{suffix}",
        new_node["relativePath"].as_str().unwrap()
    ));
    let decode = |path: &Path| {
        image::open(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            .into_rgba8()
    };
    assert!(
        decode(&previous) == decode(&current),
        "RGBA differs: {}",
        current.display()
    );
}
