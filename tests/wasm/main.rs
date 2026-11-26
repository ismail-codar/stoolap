// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Tests that run in a browser: a dedicated worker in headless Chromium,
//! through `wasm-bindgen-test-runner`. Native builds compile them to nothing.
//!
//! ```text
//! CHROMEDRIVER=<chromedriver> cargo test --target wasm32-unknown-unknown \
//!     --no-default-features --features wasm,zstd --test wasm
//! ```

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod opfs;
