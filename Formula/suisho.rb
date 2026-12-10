class Suisho < Formula
  desc "Crystal-clear desktop music player for Linux and macOS"
  homepage "https://github.com/Seraphaeldev/suisho"
  license "Apache-2.0"
  head "https://github.com/Seraphaeldev/suisho.git", branch: "main"

  depends_on "rust" => :build
  depends_on "yt-dlp"
  depends_on "ffmpeg"

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_predicate bin/"suisho", :exist?
  end
end
