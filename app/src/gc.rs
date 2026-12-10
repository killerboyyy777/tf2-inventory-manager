//! GC bridge.
//!
//! Two transports, tried in order:
//!
//! 1. **ISteamClient** (`steamclient64.dll`) — `CreateSteamPipe` →
//!    `ConnectToGlobalUser` → `GetISteamGenericInterface("SteamGameCoordinator001")`.
//!    This is what Jengerer's Item Manager does. It never calls `SteamAPI_Init`, so
//!    Steam does **not** register the process as a game: no Steam overlay hook and no
//!    "In-Game: Team Fortress 2" status.
//! 2. **SteamAPI_Init** — fallback if the client path is unavailable. Works, but Steam
//!    injects its overlay into our window.

use anyhow::{bail, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_void, CString};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const PROTO_MASK: u32 = 0x8000_0000;

type InitFn = unsafe extern "C" fn() -> bool;
type ShutdownFn = unsafe extern "C" fn();
type RunCallbacksFn = unsafe extern "C" fn();
type GetHSteamUserFn = unsafe extern "C" fn() -> i32;
type FindUserInterfaceFn = unsafe extern "C" fn(i32, *const c_char) -> *mut c_void;
type CreateInterfaceFn = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;

type SendFn = unsafe extern "C" fn(*mut c_void, u32, *const c_void, u32) -> i32;
type AvailFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> bool;
type RetrieveFn = unsafe extern "C" fn(*mut c_void, *mut u32, *mut c_void, u32, *mut u32) -> i32;

#[repr(C)]
struct GcVtable {
    send: SendFn,
    is_message_available: AvailFn,
    retrieve: RetrieveFn,
}

/// A decoded message off the GC pipe.
pub struct GcMessage {
    pub type_id: u32,
    pub protobuf: bool,
    pub payload: Vec<u8>,
}

enum Backend {
    /// SteamAPI_Init path: Shutdown on drop.
    Api(ShutdownFn),
    /// ISteamClient path: release the pipe on drop.
    Client {
        release_pipe: unsafe extern "C" fn(*mut c_void, i32) -> bool,
        release_user: unsafe extern "C" fn(*mut c_void, i32, i32) -> bool,
        client: *mut c_void,
        pipe: i32,
        user: i32,
    },
}

pub struct Bridge {
    _lib: Library,
    /// None on the ISteamClient path — nothing to pump, we poll the GC directly.
    run_callbacks: Option<RunCallbacksFn>,
    gc: *mut c_void,
    vtable: GcVtable,
    backend: Backend,
    /// Which transport won (for logging).
    pub transport: &'static str,
}

fn steam_root_from(dll_path: &str) -> Option<PathBuf> {
    for anc in Path::new(dll_path).ancestors() {
        if anc
            .file_name()
            .map(|n| n.eq_ignore_ascii_case("steamapps"))
            .unwrap_or(false)
        {
            return anc.parent().map(|p| p.to_path_buf());
        }
    }
    None
}

impl Bridge {
    /// Attach to the running Steam client, preferring the overlay-free path.
    pub fn attach(dll_path: &str, app_id: u32) -> Result<Self> {
        // JIM sets this before loading steamclient; keep the same behaviour. The
        // steam_appid.txt file is only needed by the SteamAPI_Init fallback below, so
        // do not require a writable working directory on the preferred client path.
        unsafe { std::env::set_var("SteamAppId", app_id.to_string()) };

        match unsafe { Self::attach_steamclient(dll_path) } {
            Ok(bridge) => Ok(bridge),
            Err(e) => {
                eprintln!(
                    "[gc] ISteamClient path unavailable ({e:#}); falling back to SteamAPI (Steam overlay will attach)"
                );
                Self::attach_steamapi(dll_path, app_id)
            }
        }
    }

    unsafe fn attach_steamclient(dll_path: &str) -> Result<Self> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(root) = steam_root_from(dll_path) {
            candidates.push(root.join("steamclient64.dll"));
        }
        // libraries on other drives: try every root Windows reports
        for drive in 'C'..='Z' {
            candidates.push(PathBuf::from(format!("{drive}:/Steam/steamclient64.dll")));
        }
        candidates.push(PathBuf::from("C:/Program Files (x86)/Steam/steamclient64.dll"));

        let path = candidates
            .iter()
            .find(|p| p.exists())
            .ok_or_else(|| anyhow::anyhow!("steamclient64.dll not found"))?;

        // steamclient64.dll pulls in tier0/vstdlib from the Steam folder; Windows only
        // finds those if that directory is on the search path. JIM does the same thing
        // by loading it after switching into the Steam directory.
        let previous_dir = std::env::current_dir().ok();
        if let Some(root) = path.parent() {
            let _ = std::env::set_current_dir(root);
        }
        let lib_result = Library::new(path).with_context(|| format!("loading {}", path.display()));
        if let Some(prev) = previous_dir {
            let _ = std::env::set_current_dir(prev);
        }
        let lib = lib_result?;

        let create_interface: libloading::Symbol<CreateInterfaceFn> =
            lib.get(b"CreateInterface\0")?;

        let mut client: *mut c_void = std::ptr::null_mut();
        for version in [
            "SteamClient022",
            "SteamClient021",
            "SteamClient020",
            "SteamClient019",
            "SteamClient018",
        ] {
            let name = CString::new(version)?;
            let mut rc: i32 = 0;
            let ptr = create_interface(name.as_ptr(), &mut rc);
            if !ptr.is_null() {
                client = ptr;
                break;
            }
        }
        if client.is_null() {
            bail!("CreateInterface returned null for every SteamClient version");
        }

        // ISteamClient vtable: 0 CreateSteamPipe, 1 BReleaseSteamPipe, 2 ConnectToGlobalUser,
        // 4 ReleaseUser, 12 GetISteamGenericInterface. Do not claim a longer array
        // from a vtable whose real length we do not know.
        let vtbl = *(client as *const *const usize);
        let entries = std::slice::from_raw_parts(vtbl, 13);
        let create_pipe: unsafe extern "C" fn(*mut c_void) -> i32 = std::mem::transmute(entries[0]);
        let release_pipe: unsafe extern "C" fn(*mut c_void, i32) -> bool =
            std::mem::transmute(entries[1]);
        let connect_user: unsafe extern "C" fn(*mut c_void, i32) -> i32 =
            std::mem::transmute(entries[2]);
        let release_user: unsafe extern "C" fn(*mut c_void, i32, i32) -> bool =
            std::mem::transmute(entries[4]);
        let get_generic: unsafe extern "C" fn(*mut c_void, i32, i32, *const c_char) -> *mut c_void =
            std::mem::transmute(entries[12]);

        let pipe = create_pipe(client);
        if pipe == 0 {
            bail!("CreateSteamPipe returned 0");
        }
        let user = connect_user(client, pipe);
        if user == 0 {
            release_pipe(client, pipe);
            bail!("ConnectToGlobalUser returned 0 (is the Steam client logged in?)");
        }

        let gc_version = CString::new("SteamGameCoordinator001")?;
        let generic = get_generic(client, user, pipe, gc_version.as_ptr());
        if generic.is_null() || (*(generic as *const *const GcVtable)).is_null() {
            release_user(client, pipe, user);
            release_pipe(client, pipe);
            bail!("GetISteamGenericInterface returned a null GC interface or vtable");
        }
        let gc = generic;
        let vtable = std::ptr::read(*(gc as *const *const GcVtable));

        Ok(Bridge {
            _lib: lib,
            run_callbacks: None,
            gc,
            vtable,
            backend: Backend::Client { release_pipe, release_user, client, pipe, user },
            transport: "ISteamClient",
        })
    }

    fn attach_steamapi(dll_path: &str, app_id: u32) -> Result<Self> {
        // Only the SteamAPI_Init path needs the appid file in the process folder.
        let _ = std::fs::write("steam_appid.txt", app_id.to_string());
        unsafe {
            let lib = Library::new(dll_path).with_context(|| format!("loading {dll_path}"))?;

            // Copy function pointers out so the library handle can be moved later.
            let (init, shutdown, run_callbacks, get_h_user, find_iface) = {
                let init: libloading::Symbol<InitFn> = lib.get(b"SteamAPI_Init\0")?;
                let shutdown: libloading::Symbol<ShutdownFn> = lib.get(b"SteamAPI_Shutdown\0")?;
                let run_cb: libloading::Symbol<RunCallbacksFn> =
                    lib.get(b"SteamAPI_RunCallbacks\0")?;
                let get_h_user: libloading::Symbol<GetHSteamUserFn> =
                    lib.get(b"SteamAPI_GetHSteamUser\0")?;
                let find_iface: libloading::Symbol<FindUserInterfaceFn> =
                    lib.get(b"SteamInternal_FindOrCreateUserInterface\0")?;
                (*init, *shutdown, *run_cb, *get_h_user, *find_iface)
            };

            if !init() {
                shutdown();
                bail!("SteamAPI_Init failed — is Steam running and logged in? Is TF2 closed?");
            }

            let h_user = get_h_user();
            let version = b"SteamGameCoordinator001\0";
            let gc = find_iface(h_user, version.as_ptr() as *const c_char);
            if gc.is_null() {
                shutdown();
                bail!("could not obtain ISteamGameCoordinator001");
            }

            let vtbl_ptr = *(gc as *const *const GcVtable);
            if vtbl_ptr.is_null() {
                shutdown();
                bail!("GC interface has a null vtable");
            }
            let vtable = std::ptr::read(vtbl_ptr);

            Ok(Bridge {
                _lib: lib,
                run_callbacks: Some(run_callbacks),
                gc,
                vtable,
                backend: Backend::Api(shutdown),
                transport: "SteamAPI",
            })
        }
    }

    pub fn run_callbacks(&self) {
        if let Some(f) = self.run_callbacks {
            unsafe { f() }
        }
    }

    pub fn send_raw(&self, msg_type: u32, data: &[u8]) -> Result<()> {
        let res = unsafe {
            (self.vtable.send)(
                self.gc,
                msg_type,
                data.as_ptr() as *const c_void,
                data.len() as u32,
            )
        };
        if res != 0 {
            bail!("SendMessage failed with EGCResults {res}");
        }
        Ok(())
    }

    /// Legacy (non-protobuf) message: 18-byte GC v1 header + body.
    pub fn send_legacy(&self, msg_type: u32, body: &[u8]) -> Result<()> {
        let mut buf = Vec::with_capacity(18 + body.len());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        buf.extend_from_slice(body);
        self.send_raw(msg_type, &buf)
    }

    /// Protobuf message: [type|0x80000000][hdrLen=0][payload].
    pub fn send_proto<M: prost::Message>(&self, msg_type: u32, msg: &M) -> Result<()> {
        let body = msg.encode_to_vec();
        let mut buf = Vec::with_capacity(8 + body.len());
        buf.extend_from_slice(&(msg_type | PROTO_MASK).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&body);
        self.send_raw(msg_type | PROTO_MASK, &buf)
    }

    /// Pull one waiting message, if any.
    pub fn poll(&self) -> Option<GcMessage> {
        let mut size: u32 = 0;
        let available = unsafe { (self.vtable.is_message_available)(self.gc, &mut size) };
        if !available {
            return None;
        }
        // Always retrieve an available message, even an empty one. Returning early with
        // size == 0 leaves it at the head of the FIFO and stalls every later message.

        let mut buf = vec![0u8; size.max(1) as usize];
        let mut type_id: u32 = 0;
        let mut read: u32 = 0;
        let res = unsafe {
            (self.vtable.retrieve)(
                self.gc,
                &mut type_id,
                buf.as_mut_ptr() as *mut c_void,
                size,
                &mut read,
            )
        };
        if res != 0 {
            // A failed retrieve can leave the same message at the queue head. Report a
            // consumable no-op so callers keep making progress and time out honestly.
            eprintln!("[gc] RetrieveMessage failed with EGCResults {res}");
            return Some(GcMessage { type_id: 0, protobuf: false, payload: Vec::new() });
        }
        buf.truncate(read as usize);

        let protobuf = type_id & PROTO_MASK != 0;
        let base = type_id & !PROTO_MASK;
        let payload = if protobuf {
            if buf.len() < 8 {
                return None;
            }
            let hdr_len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
            let start = 8 + hdr_len;
            if buf.len() < start {
                return None;
            }
            buf[start..].to_vec()
        } else {
            buf.get(4..).unwrap_or(&[]).to_vec()
        };

        Some(GcMessage { type_id: base, protobuf, payload })
    }

    /// Wait until something arrives or the deadline passes.
    pub fn pump_for(&self, limit: Duration) -> Option<GcMessage> {
        let start = Instant::now();
        while start.elapsed() < limit {
            self.run_callbacks();
            if let Some(msg) = self.poll() {
                return Some(msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        unsafe {
            match self.backend {
                Backend::Api(shutdown) => shutdown(),
                Backend::Client { release_pipe, release_user, client, pipe, user } => {
                    release_user(client, pipe, user);
                    release_pipe(client, pipe);
                }
            }
        }
    }
}
