// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use tonic_build::manual::{Builder, Method, Service};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let search = Method::builder()
        .name("search")
        .route_name("Search")
        .input_type("crate::rpc::Packet")
        .output_type("crate::rpc::Packet")
        .codec_path("tonic_prost::ProstCodec")
        .build();

    Builder::new().compile(&[Service::builder()
        .name("Worker")
        .package("paradedb.fleet.v1")
        .method(search)
        .build()]);
}
