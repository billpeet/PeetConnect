//! Prints what the compositor offers this executable: outputs, windows, and pictures of each
//! output.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let desktop = peet_wayland::Desktop::get()?;
    println!("{desktop:?}");
    for output in desktop.outputs() {
        println!("{output:?}");
        if desktop.is_hyprland() {
            let source = peet_wayland::Source::Output(&output.name);
            match peet_wayland::ScreenCopy::new(source, 60, true) {
                Ok(copy) => println!("  pictures of {:?}", copy.size()),
                Err(err) => println!("  no pictures: {err}"),
            }
            continue;
        }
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
        Ok(mut input) => println!("fake input, keysym {}", input.has_keysym()),
        Err(err) => println!("no fake input: {err}"),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
