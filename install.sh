cargo build --release && rm -rf ~/.bin/celeste && cp target/release/celeste ~/.bin/celeste && celeste server down && echo installed
