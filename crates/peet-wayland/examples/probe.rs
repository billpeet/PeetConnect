//! Prints what the compositor offers this executable: outputs, windows, and a stream's node.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let desktop = peet_wayland::Desktop::get()?;
    println!("{desktop:?}");
    for output in desktop.outputs() {
        println!("{output:?}");
        match desktop.stream_output(&output.name) {
            Ok(stream) => println!("  stream node {}", stream.node()),
            Err(err) => println!("  no stream: {err}"),
        }
    }
    match desktop.windows() {
        Ok(windows) => println!("{} windows", windows.len()),
        Err(err) => println!("no window list: {err}"),
    }
    match desktop.fake_input() {
        Ok(input) => println!("fake input, keysym {}", input.has_keysym()),
        Err(err) => println!("no fake input: {err}"),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
