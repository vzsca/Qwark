use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    thread,
};

fn main() -> io::Result<()> {
    // The inference server is reachable only from processes in the same
    // network namespace. Docker exec carries the byte stream to the Core.
    let socket = TcpStream::connect("127.0.0.1:8080")?;
    let mut socket_reader = socket.try_clone()?;

    thread::spawn(move || {
        let mut socket_writer = socket;
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let _ = io::copy(&mut input, &mut socket_writer);
        let _ = socket_writer.shutdown(Shutdown::Write);
    });

    let stdout = io::stdout();
    let mut output = stdout.lock();
    io::copy(&mut socket_reader, &mut output)?;
    output.flush()
}
