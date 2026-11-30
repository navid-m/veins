#pragma once

namespace vn {

// Register the lazy-chunk fetch hook used by the store. Safe to call more than
// once; the last registration wins.
void install_promisor_fetcher();

} // namespace vn
