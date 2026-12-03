fn main() {
    println!("cargo:rerun-if-changed=tool.json");
    println!("cargo:rerun-if-changed=packaging/version.rc");
    println!("cargo:rerun-if-changed=packaging/cli-version.rc");
    let definition: serde_json::Value =
        serde_json::from_str(include_str!("tool.json")).expect("tool.json を読み込めません");
    let product_version = definition["version"]
        .as_str()
        .expect("tool.json の version に製品版を指定してください");
    let base_version = env!("CARGO_PKG_VERSION");
    let parts: Vec<u16> = product_version
        .split('.')
        .map(|part| {
            let number = part.parse::<u16>().expect("製品版の各成分は0〜65535です");
            assert_eq!(
                part,
                number.to_string(),
                "製品版の成分は標準の十進表記にしてください"
            );
            number
        })
        .collect();
    let (major, minor, patch, correction) = match *parts.as_slice() {
        [major, minor, patch] if product_version == base_version => (major, minor, patch, 0),
        [major, minor, patch, correction]
            if correction > 0
                && product_version.strip_suffix(&format!(".{correction}"))
                    == Some(base_version) =>
        {
            (major, minor, patch, correction)
        }
        _ => panic!("製品版は Cargo の3成分版、または同じ系列の正の第4成分付きにしてください"),
    };
    println!("cargo:rustc-env=TALKRECORDER_PRODUCT_VERSION={product_version}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=src/capture/application_activation.cpp");
        cc::Build::new()
            .cpp(true)
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/utf-8")
            .file("src/capture/application_activation.cpp")
            .compile("talkrecorder_application_activation");
        println!("cargo:rustc-link-lib=mmdevapi");
        let version = format!("APP_VERSION={major},{minor},{patch},{correction}");
        let text = format!("APP_VERSION_TEXT=\"{product_version}\"");
        embed_resource::compile_for("packaging/version.rc", ["TalkRecorder"], [&version, &text])
            .manifest_required()
            .expect("Windows の製品名と版を埋め込めません");
        embed_resource::compile_for(
            "packaging/cli-version.rc",
            ["TalkRecorder-cli"],
            [&version, &text],
        )
        .manifest_required()
        .expect("CLI の製品名と版を埋め込めません");
    }
}
