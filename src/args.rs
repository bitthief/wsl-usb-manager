use std::process::ExitCode;

/// Parsed command-line arguments
#[derive(Default)]
pub struct Args {
    /// Start the application minimized to the system tray
    pub minimized: bool,
    /// Folder of an owner engine's files (see owner.rs); enables the owner menu
    pub owner_dir: Option<std::path::PathBuf>,
    /// Vendor id of the devices that engine hands out (default 1050)
    pub owner_vid: Option<String>,
}

impl Args {
    pub fn parse() -> Result<Self, ExitCode> {
        let mut args = Args::default();

        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--owner-dir" => match it.next() {
                    Some(dir) if std::path::Path::new(&dir).is_absolute() => {
                        args.owner_dir = Some(std::path::PathBuf::from(dir))
                    }
                    _ => {
                        eprintln!("Error: --owner-dir needs an absolute folder path");
                        return Err(ExitCode::FAILURE);
                    }
                },
                "--owner-vid" => match it.next() {
                    Some(vid) if vid.len() == 4 && vid.bytes().all(|b| b.is_ascii_hexdigit()) => {
                        args.owner_vid = Some(vid)
                    }
                    _ => {
                        eprintln!("Error: --owner-vid needs four hex digits");
                        return Err(ExitCode::FAILURE);
                    }
                },
                "--version" | "-v" => {
                    print_version();
                    return Err(ExitCode::SUCCESS);
                }
                "--help" | "-h" => {
                    print_help();
                    return Err(ExitCode::SUCCESS);
                }
                "--minimized" => {
                    args.minimized = true;
                }
                _ => {
                    eprintln!("Error: Unknown argument '{}'", arg);
                    return Err(ExitCode::FAILURE);
                }
            }
        }

        if args.owner_vid.is_some() && args.owner_dir.is_none() {
            eprintln!("Error: --owner-vid needs --owner-dir");
            return Err(ExitCode::FAILURE);
        }

        Ok(args)
    }
}

fn print_version() {
    println!(env!("CARGO_PKG_VERSION"));
}

fn print_help() {
    println!(concat!(
        "WSL USB Manager - Manage USB devices for WSL\n\n",
        "USAGE:\n",
        "    wsl-usb-manager [OPTIONS]\n\n",
        "OPTIONS:\n",
        "    -h, --help         Print help information\n",
        "    -v, --version      Print version information\n",
        "        --minimized    Start minimized to the system tray\n",
        "        --owner-dir <folder>\n",
        "                       Enable the owner menu for an engine's files in <folder>\n",
        "        --owner-vid <vid>\n",
        "                       Vendor id of the devices that engine hands out (default 1050)\n",
    ));
}
