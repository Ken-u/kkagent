/*
 * SwiftPM shim for the kkagent C ABI.
 *
 * The real header lives with the Rust crate (crates/kkagent-ffi/include) and is
 * copied to sdk/swift/Vendor/include by scripts/build-swift.sh, so there is a
 * single source of truth for the declarations.
 */

#ifndef KKAGENT_SWIFT_SHIM_H
#define KKAGENT_SWIFT_SHIM_H

#include "../../Vendor/include/kkagent_ffi.h"

#endif /* KKAGENT_SWIFT_SHIM_H */
