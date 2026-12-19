//! `cons`, the CarvOS console service (P3.4); see the library half (`lib.rs`) for what it does.
//! On host targets it builds as an empty stub so workspace host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(console::main);

#[cfg(target_os = "none")]
mod console {
    extern crate alloc;

    use alloc::boxed::Box;

    use carv_rt::carv_abi::{Message, ObjectType, init};
    use carv_rt::console::{
        INPUT, LINE, LINE_PART, MAX_CHUNK, NOTHING, RAW, RAW_BYTES, READ, WRITE, WRITE_NOW,
        decode_payload, encode_labelled,
    };
    use carv_rt::{println, runtime, sys};
    use cons::{LineDiscipline, Outputs};

    // The CSpace `svcmgr` gives the console (services/svcmgr/src/lib.rs).
    /// Notification to signal once ready.
    const READY: u64 = init::FIRST_FREE;
    /// The console endpoint, unbadged, with READ and WRITE.
    const ENDPOINT: u64 = init::FIRST_FREE + 1;
    /// COM1's eight I/O ports.
    const UART: u64 = init::FIRST_FREE + 2;
    /// COM1's interrupt line.
    const UART_IRQ: u64 = init::FIRST_FREE + 3;
    // Slots `cons` creates for itself.
    const IRQ_NOTIFICATION: u64 = init::FIRST_FREE + 4;
    const INPUT_THREAD: u64 = init::FIRST_FREE + 5;

    // 16550 UART registers (offsets from the base port).
    const DATA: u64 = 0;
    const INTERRUPT_ENABLE: u64 = 1;
    const MODEM_CONTROL: u64 = 4;
    const LINE_STATUS: u64 = 5;
    const DATA_READY: u64 = 1 << 0;
    const TRANSMIT_EMPTY: u64 = 1 << 5;
    /// Interrupt on received data.
    const RX_INTERRUPT: u64 = 1 << 0;
    /// DTR, RTS and OUT2 (OUT2 gates the UART's interrupt line on PC hardware).
    const MODEM_IRQ_ON: u64 = 0x0b;

    const INPUT_STACK_BYTES: usize = 16 * 1024;

    /// Writes bytes to the UART, waiting for room before each.
    fn emit(bytes: &[u8]) {
        for &b in bytes {
            while sys::io_port_in(UART, LINE_STATUS, 1).is_ok_and(|s| s & TRANSMIT_EMPTY == 0) {}
            let _ = sys::io_port_out(UART, DATA, 1, u64::from(b));
        }
    }

    /// The console's main thread: set up the UART and its input thread, report ready, serve.
    pub fn main() {
        // Output that is not a client's goes straight to the UART too, so it cannot interleave
        // with client lines (they are only ever written by this thread).
        let run = runtime::start_arg();
        emit(alloc::format!("cons: console up (run {run})\n").as_bytes());
        let input = start_input();
        if let Err(e) = input {
            emit(alloc::format!("cons: no serial input: {e:?}\n").as_bytes());
        }
        if let Err(e) = sys::signal(READY) {
            println!("cons: cannot signal svcmgr: {e:?}");
        }
        serve();
    }

    /// Enables the UART's receive interrupt and starts the thread that forwards typed bytes.
    fn start_input() -> carv_rt::Result<()> {
        sys::budget_create(
            init::ROOT_BUDGET,
            ObjectType::Notification,
            IRQ_NOTIFICATION,
            0,
            0,
        )?;
        sys::irq_bind(UART_IRQ, IRQ_NOTIFICATION)?;
        sys::io_port_out(UART, MODEM_CONTROL, 1, MODEM_IRQ_ON)?;
        sys::io_port_out(UART, INTERRUPT_ENABLE, 1, RX_INTERRUPT)?;
        sys::budget_create(init::ROOT_BUDGET, ObjectType::Thread, INPUT_THREAD, 0, 0)?;
        // The stack lives as long as the process: leak it.
        let stack = Box::leak(alloc::vec![0u8; INPUT_STACK_BYTES].into_boxed_slice());
        let top = (stack.as_ptr() as u64 + INPUT_STACK_BYTES as u64) & !15;
        sys::thread_start(
            INPUT_THREAD,
            input_thread as extern "C" fn(u64) -> ! as usize as u64,
            top - 8,
            0,
            None,
        )
    }

    /// Waits for UART interrupts and sends what arrived to the main thread as `INPUT`.
    extern "C" fn input_thread(_: u64) -> ! {
        loop {
            if sys::wait(IRQ_NOTIFICATION).is_err() {
                runtime::exit_thread(INPUT_THREAD);
            }
            let mut buf = [0u8; MAX_CHUNK];
            let mut len = 0;
            while sys::io_port_in(UART, LINE_STATUS, 1).is_ok_and(|s| s & DATA_READY != 0) {
                buf[len] = sys::io_port_in(UART, DATA, 1).unwrap_or(0) as u8;
                len += 1;
                if len == MAX_CHUNK {
                    forward(&buf[..len]);
                    len = 0;
                }
            }
            if len > 0 {
                forward(&buf[..len]);
            }
        }
    }

    fn forward(bytes: &[u8]) {
        if let Some(message) = encode_labelled(INPUT, bytes) {
            let _ = sys::send(ENDPOINT, &message);
        }
    }

    /// The request loop: every reply goes out with the next receive.
    fn serve() -> ! {
        let mut outputs = Outputs::new();
        let mut keyboard = LineDiscipline::new();
        let mut message = Message::default();
        let mut received = sys::recv(ENDPOINT, &mut message);
        loop {
            let reply = match received {
                Ok(r) => handle(r.badge, &message, &mut outputs, &mut keyboard),
                Err(_) => Message::default(),
            };
            message = reply;
            received = sys::reply_recv(ENDPOINT, &mut message);
        }
    }

    fn handle(
        badge: u64,
        message: &Message,
        outputs: &mut Outputs,
        keyboard: &mut LineDiscipline,
    ) -> Message {
        let mut bytes = [0u8; MAX_CHUNK];
        match message.label {
            WRITE => {
                if let Some(n) = decode_payload(message, &mut bytes) {
                    outputs.write(badge, &bytes[..n], emit);
                }
                Message::default()
            }
            // Only cons itself holds the unbadged capability.
            INPUT if badge == 0 => {
                if let Some(n) = decode_payload(message, &mut bytes) {
                    for &b in &bytes[..n] {
                        keyboard.feed(b, emit);
                    }
                }
                Message::default()
            }
            WRITE_NOW => {
                if let Some(n) = decode_payload(message, &mut bytes) {
                    outputs.write_now(badge, &bytes[..n], emit);
                }
                Message::default()
            }
            RAW => {
                if let Some(1) = decode_payload(message, &mut bytes) {
                    keyboard.set_raw(badge, bytes[0] == 1);
                }
                encode_labelled(NOTHING, &[]).unwrap_or_default()
            }
            READ if keyboard.raw_owner() == Some(badge) => {
                match keyboard.read_raw(badge, MAX_CHUNK) {
                    Some(chunk) if !chunk.is_empty() => {
                        encode_labelled(RAW_BYTES, &chunk).unwrap_or_default()
                    }
                    _ => encode_labelled(NOTHING, &[]).unwrap_or_default(),
                }
            }
            READ => match keyboard.read(badge, MAX_CHUNK) {
                Some((chunk, end)) => {
                    let label = if end { LINE } else { LINE_PART };
                    encode_labelled(label, &chunk).unwrap_or_default()
                }
                None => encode_labelled(NOTHING, &[]).unwrap_or_default(),
            },
            _ => encode_labelled(NOTHING, &[]).unwrap_or_default(),
        }
    }
}
