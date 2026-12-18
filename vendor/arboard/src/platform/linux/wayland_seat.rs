//! Folio extension: reads the regular clipboard through the application's own Wayland
//! connection (`wl_data_device`).
//!
//! The data-control protocols that `wayland.rs` uses are privileged: compositors hide them
//! from sandboxed clients (KWin from Flatpak apps), so arboard falls back to X11. Xwayland
//! only receives the Wayland clipboard while an X11 window has focus, so a Wayland window
//! then reads nothing. The ordinary data device works for every client, but only on the
//! connection that owns the focused window, so the application hands its display over
//! with [`set_display`]. Writes keep going through X11, which compositors do forward to
//! Wayland clients.

use std::{
	ffi::c_void,
	io::Read,
	os::{fd::AsFd, unix::net::UnixStream},
	sync::Mutex,
	time::{Duration, Instant},
};

use wayland_backend::sys::client::Backend;
use wayland_client::{
	event_created_child,
	globals::{registry_queue_init, GlobalListContents},
	protocol::{
		wl_data_device::{self, WlDataDevice},
		wl_data_device_manager::WlDataDeviceManager,
		wl_data_offer::{self, WlDataOffer},
		wl_registry::WlRegistry,
		wl_seat::WlSeat,
	},
	Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};

/// How long a clipboard owner may take to send its data.
const TIMEOUT: Duration = Duration::from_secs(2);

static READER: Mutex<Option<Reader>> = Mutex::new(None);

struct Reader {
	connection: Connection,
	queue: EventQueue<State>,
	state: State,
	// Kept alive so the compositor keeps sending selections.
	_device: WlDataDevice,
}

#[derive(Default)]
struct State {
	selection: Option<WlDataOffer>,
	drag: Option<WlDataOffer>,
}

#[derive(Default)]
struct OfferMimes(Mutex<Vec<String>>);

/// Reads the clipboard through `display`, a `wl_display` the application keeps open for the
/// rest of the process, instead of falling back to X11.
///
/// # Safety
///
/// `display` must be a valid `wl_display` pointer that outlives every clipboard use.
pub unsafe fn set_display(display: *mut c_void) {
	let Ok(mut reader) = READER.lock() else { return };
	if reader.is_none() && !display.is_null() {
		*reader = Reader::new(Backend::from_foreign_display(display.cast()));
	}
}

impl Reader {
	fn new(backend: Backend) -> Option<Self> {
		let connection = Connection::from_backend(backend);
		let (globals, queue) = registry_queue_init::<State>(&connection).ok()?;
		let qh = queue.handle();
		let manager: WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).ok()?;
		let seat: WlSeat = globals.bind(&qh, 1..=1, ()).ok()?;
		let device = manager.get_data_device(&seat, &qh, ());
		connection.flush().ok()?;
		Some(Self { connection, queue, state: State::default(), _device: device })
	}

	fn read(&mut self, mimes: &[&str]) -> Option<(String, Vec<u8>)> {
		// Picks up the latest selection; the compositor sends it while a window has focus.
		self.queue.roundtrip(&mut self.state).ok()?;
		let offer = self.state.selection.as_ref()?;
		let mime = {
			let offered = offer.data::<OfferMimes>()?.0.lock().ok()?;
			mimes.iter().find(|mime| offered.iter().any(|o| o == *mime))?.to_string()
		};
		let (mut read, write) = UnixStream::pair().ok()?;
		offer.receive(mime.clone(), write.as_fd());
		self.connection.flush().ok()?;
		drop(write);

		let deadline = Instant::now() + TIMEOUT;
		let mut bytes = Vec::new();
		let mut chunk = vec![0; 64 * 1024];
		loop {
			let left = deadline.checked_duration_since(Instant::now())?;
			read.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
			match read.read(&mut chunk) {
				Ok(0) => break,
				Ok(n) => bytes.extend_from_slice(&chunk[..n]),
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
				Err(_) => return None,
			}
		}
		Some((mime, bytes))
	}
}

/// The clipboard in the first of `mimes` it offers, with that MIME type, when a display was
/// set and the clipboard holds one of them.
pub(crate) fn read(mimes: &[&str]) -> Option<(String, Vec<u8>)> {
	READER.lock().ok()?.as_mut()?.read(mimes)
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &WlRegistry,
		_: <WlRegistry as Proxy>::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<WlSeat, ()> for State {
	fn event(
		_: &mut Self,
		_: &WlSeat,
		_: <WlSeat as Proxy>::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<WlDataDeviceManager, ()> for State {
	fn event(
		_: &mut Self,
		_: &WlDataDeviceManager,
		_: <WlDataDeviceManager as Proxy>::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<WlDataDevice, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlDataDevice,
		event: wl_data_device::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_data_device::Event::Selection { id } => {
				if let Some(old) = std::mem::replace(&mut state.selection, id) {
					if state.selection.as_ref() != Some(&old) {
						old.destroy();
					}
				}
			}
			// Drags are the window's business; their offers are only released here.
			wl_data_device::Event::Enter { id, .. } => {
				if let Some(old) = std::mem::replace(&mut state.drag, id) {
					old.destroy();
				}
			}
			wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
				if let Some(old) = state.drag.take() {
					old.destroy();
				}
			}
			_ => {}
		}
	}

	event_created_child!(State, WlDataDevice, [
		wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferMimes::default()),
	]);
}

impl Dispatch<WlDataOffer, OfferMimes> for State {
	fn event(
		_: &mut Self,
		_: &WlDataOffer,
		event: wl_data_offer::Event,
		mimes: &OfferMimes,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_data_offer::Event::Offer { mime_type } = event {
			if let Ok(mut mimes) = mimes.0.lock() {
				mimes.push(mime_type);
			}
		}
	}
}
