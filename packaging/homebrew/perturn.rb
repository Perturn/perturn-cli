# Homebrew formula template for Perturn/homebrew-tap (`brew install Perturn/tap/perturn`).
#
# Release checklist:
#   1. Update `version` and release tag URLs below to match the published GitHub Release.
#   2. Replace each `sha256` placeholder with the corresponding digest from `SHA256SUMS.txt`.
class Perturn < Formula
  desc "Open-source Rust CLI AI coding agent"
  homepage "https://perturn.ai"
  version "0.2.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Perturn/perturn-cli/releases/download/v0.2.0/perturn-aarch64-apple-darwin.tar.gz"
      # TODO: Replace with SHA-256 of perturn-aarch64-apple-darwin.tar.gz from SHA256SUMS.txt
      sha256 "REPLACE_WITH_SHA256_FOR_AARCH64_APPLE_DARWIN"
    end

    on_intel do
      url "https://github.com/Perturn/perturn-cli/releases/download/v0.2.0/perturn-x86_64-apple-darwin.tar.gz"
      # TODO: Replace with SHA-256 of perturn-x86_64-apple-darwin.tar.gz from SHA256SUMS.txt
      sha256 "REPLACE_WITH_SHA256_FOR_X86_64_APPLE_DARWIN"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Perturn/perturn-cli/releases/download/v0.2.0/perturn-aarch64-unknown-linux-gnu.tar.gz"
      # TODO: Replace with SHA-256 of perturn-aarch64-unknown-linux-gnu.tar.gz from SHA256SUMS.txt
      sha256 "REPLACE_WITH_SHA256_FOR_AARCH64_UNKNOWN_LINUX_GNU"
    end

    on_intel do
      url "https://github.com/Perturn/perturn-cli/releases/download/v0.2.0/perturn-x86_64-unknown-linux-gnu.tar.gz"
      # TODO: Replace with SHA-256 of perturn-x86_64-unknown-linux-gnu.tar.gz from SHA256SUMS.txt
      sha256 "REPLACE_WITH_SHA256_FOR_X86_64_UNKNOWN_LINUX_GNU"
    end
  end

  def install
    bin.install "perturn"
  end

  test do
    assert_match "perturn", shell_output("#{bin}/perturn --version")
  end
end
