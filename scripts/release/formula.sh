#!/usr/bin/env bash
set -euo pipefail

# Prints the Homebrew formula of a release, made from its checksums:
#
#   scripts/release/formula.sh v2.0.0 SHA256SUMS

version="${1:?usage: $0 <tag> <SHA256SUMS>}"
version="${version#v}"
sums="${2:?usage: $0 <tag> <SHA256SUMS>}"

# The url and sha256 lines of one platform's package.
package() {
  local tarball="atellar_${version}_$1.tar.gz" sum
  sum="$(awk -v file="${tarball}" '$2 == file { print $1 }' "${sums}")"
  [[ -n "${sum}" ]] || { echo "error: ${sums} does not name ${tarball}" >&2; exit 1; }
  echo "      url \"https://github.com/hasirciogluhq/atellar/releases/download/v${version}/${tarball}\""
  echo "      sha256 \"${sum}\""
}

darwin_arm64="$(package darwin_arm64)"
darwin_amd64="$(package darwin_amd64)"
linux_arm64="$(package linux_arm64)"
linux_amd64="$(package linux_amd64)"

cat <<FORMULA
# Written by the release workflow of hasirciogluhq/atellar (scripts/release/formula.sh).
class Atellar < Formula
  desc "Multi-cluster container orchestrator"
  homepage "https://github.com/hasirciogluhq/atellar"
  version "${version}"
  license :cannot_represent

  on_macos do
    on_arm do
${darwin_arm64}
    end
    on_intel do
${darwin_amd64}
    end
  end

  on_linux do
    on_arm do
${linux_arm64}
    end
    on_intel do
${linux_amd64}
    end
  end

  def install
    bin.install "atellar"
    generate_completions_from_executable(bin/"atellar", "completion")
  end

  def caveats
    on_linux do
      <<~EOS
        This is for the operator commands. The services of a Hub, a Manager or a node
        run /usr/local/bin/atellar: install that with install.sh of the release.
      EOS
    end
  end

  test do
    assert_equal "v#{version}", shell_output("#{bin}/atellar version").strip
  end
end
FORMULA
