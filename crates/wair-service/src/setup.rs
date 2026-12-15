//! The command line (`Program.cs`): the service when run without arguments, otherwise a command
//! for Setup or the SCM's recovery. Being ported (phase 5).

pub fn main() -> i32 {
    eprintln!("usage: wair-service [--install | --stop | --uninstall | --restore-native | --replug | --guard | --status]");
    2
}
