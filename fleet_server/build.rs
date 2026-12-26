// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use tonic_build::manual::{Builder, Method, Service};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let packet = |name, route| {
        Method::builder()
            .name(name)
            .route_name(route)
            .input_type("crate::rpc::Packet")
            .output_type("crate::rpc::Packet")
            .codec_path("tonic_prost::ProstCodec")
            .build()
    };

    Builder::new().compile(&[Service::builder()
        .name("Worker")
        .package("paradedb.fleet.v1")
        .method(packet("search", "Search"))
        .method(packet("coordinate", "Coordinate"))
        .build()]);

    let get_load = Method::builder()
        .name("get_load")
        .route_name("GetLoad")
        .input_type("crate::rpc::GetLoadRequest")
        .output_type("crate::rpc::GetLoadResponse")
        .codec_path("tonic_prost::ProstCodec")
        .build();
    Builder::new()
        .build_client(false)
        .compile(&[Service::builder()
            .name("SearchService")
            .package("quickwit.search")
            .method(get_load)
            .build()]);
}
