//! Test aid: inject input into a KWin session through its EIS interface
//! (`org.kde.KWin.EIS.RemoteDesktop.connectToEIS`), the way krdp does.
//! Used to drive the Linux viewer end to end inside a nested, virtual KWin
//! with its own session bus (see `continuum-desktop-linux/tests/input_e2e.sh`);
//! never point it at a desktop you're using.
//!
//! With steps (`move X Y`, `click X Y`, `drag X1 Y1 X2 Y2`, `key ctrl+l`,
//! `type 127.0.0.1:9870`, ...), does just those, a second apart. Otherwise
//! moves the pointer to (x, y), clicks, types "ab" (a with Shift held for b),
//! presses Enter, scrolls one wheel notch down and a little smoothly, then
//! presses Ctrl+Alt+Shift+S (a local viewer shortcut).
//!
//! ```sh
//! cargo run -p continuum-host --example eis_inject -- 640 400
//! ```

#[cfg(target_os = "linux")]
#[allow(deprecated)] // zvariant::OwnedFd: what this zbus deserializes into
fn main() -> anyhow::Result<()> {
  use std::os::fd::OwnedFd;
  use std::os::unix::net::UnixStream;
  use std::time::{Duration, Instant};

  use ashpd::zbus;
  use reis::ei;
  use reis::event::{DeviceCapability, EiEvent};

  // Steps `move X Y` / `click X Y`, a second apart (for driving UI),
  // instead of the default sequence.
  let words: Vec<String> = std::env::args().skip(1).collect();
  // (kind, points, text): "move"/"click" take one point, "drag" two;
  // "key" a combo like ctrl+l, "type" text.
  let mut steps: Vec<(String, Vec<f32>, String)> = Vec::new();
  let mut it = words.iter().peekable();
  while let Some(w) = it.next() {
    let n = match w.as_str() {
      "move" | "click" => 2,
      "drag" => 4,
      "key" | "type" => {
        if let Some(t) = it.next() {
          steps.push((w.clone(), Vec::new(), t.clone()));
        }
        continue;
      }
      _ => continue
    };
    let nums: Vec<f32> = (0..n).filter_map(|_| it.next()?.parse().ok()).collect();
    if nums.len() == n {
      steps.push((w.clone(), nums, String::new()));
    }
  }
  let args: Vec<f32> = words.iter().filter_map(|a| a.parse().ok()).collect();
  let (x, y) = (
    *args.first().unwrap_or(&640.0),
    *args.get(1).unwrap_or(&400.0)
  );

  // Keyboard (1) | pointer (2), as the portal's device types.
  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()?;
  let fd: zbus::zvariant::OwnedFd = rt.block_on(async {
    let conn = zbus::Connection::session().await?;
    let reply = conn
      .call_method(
        Some("org.kde.KWin"),
        "/org/kde/KWin/EIS/RemoteDesktop",
        Some("org.kde.KWin.EIS.RemoteDesktop"),
        "connectToEIS",
        &(3i32,)
      )
      .await?;
    let (fd, _cookie): (zbus::zvariant::OwnedFd, i32) = reply.body().deserialize()?;
    anyhow::Ok(fd)
  })?;
  let fd: OwnedFd = fd.into();
  let context = ei::Context::new(UnixStream::from(fd))?;
  let (connection, mut events) =
    context.handshake_blocking("continuum-test", ei::handshake::ContextType::Sender)?;

  // Wait for resumed devices with the capabilities we need.
  let mut devices: Vec<reis::event::Device> = Vec::new();
  let mut resumed = std::collections::HashSet::new();
  let deadline = Instant::now() + Duration::from_secs(5);
  let wanted = [
    DeviceCapability::PointerAbsolute,
    DeviceCapability::Button,
    DeviceCapability::Keyboard,
    DeviceCapability::Scroll
  ];
  let ready = |devices: &[reis::event::Device], resumed: &std::collections::HashSet<ei::Device>| {
    wanted.iter().all(|c| {
      devices
        .iter()
        .any(|d| d.has_capability(*c) && resumed.contains(d.device()))
    })
  };
  while !ready(&devices, &resumed) {
    if Instant::now() > deadline {
      anyhow::bail!("EIS devices didn't appear");
    }
    match events.next() {
      Some(Ok(EiEvent::SeatAdded(s))) => {
        s.seat.bind_capabilities(
          DeviceCapability::Pointer |
            DeviceCapability::PointerAbsolute |
            DeviceCapability::Keyboard |
            DeviceCapability::Button |
            DeviceCapability::Scroll
        );
        connection.flush()?;
      }
      Some(Ok(EiEvent::DeviceAdded(d))) => devices.push(d.device),
      Some(Ok(EiEvent::DeviceResumed(d))) => {
        resumed.insert(d.device.device().clone());
      }
      Some(Ok(_)) => {}
      Some(Err(e)) => anyhow::bail!("EIS: {e}"),
      None => anyhow::bail!("EIS closed")
    }
  }
  let find = |c| {
    devices
      .iter()
      .find(|d| d.has_capability(c))
      .unwrap()
      .clone()
  };
  let (abs, buttons, keyboard, scroll) = (
    find(DeviceCapability::PointerAbsolute),
    find(DeviceCapability::Button),
    find(DeviceCapability::Keyboard),
    find(DeviceCapability::Scroll)
  );

  let mut sequence = 1;
  let now_us = || {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
  };
  let mut emit =
    |d: &reis::event::Device, f: &dyn Fn(&reis::event::Device)| -> anyhow::Result<()> {
      let serial = connection.serial();
      d.device().start_emulating(serial, sequence);
      sequence += 1;
      f(d);
      d.device().frame(serial, now_us());
      d.device().stop_emulating(serial);
      connection.flush()?;
      std::thread::sleep(Duration::from_millis(120));
      Ok(())
    };
  let key = |code: u32, down: bool| {
    move |d: &reis::event::Device| {
      d.interface::<ei::Keyboard>().unwrap().key(
        code,
        if down {
          ei::keyboard::KeyState::Press
        } else {
          ei::keyboard::KeyState::Released
        }
      )
    }
  };

  if !steps.is_empty() {
    let press = |down: bool| {
      move |d: &reis::event::Device| {
        d.interface::<ei::Button>().unwrap().button(
          0x110,
          if down {
            ei::button::ButtonState::Press
          } else {
            ei::button::ButtonState::Released
          }
        )
      }
    };
    // evdev codes, US layout.
    let code = |name: &str| -> Option<u32> {
      const ROWS: [(&str, u32); 4] = [
        ("1234567890-=", 2),
        ("qwertyuiop", 16),
        ("asdfghjkl;", 30),
        ("zxcvbnm,./", 44)
      ];
      let named = match name {
        "ctrl" => 29,
        "shift" => 42,
        "alt" => 56,
        "super" => 125,
        "enter" => 28,
        "escape" | "esc" => 1,
        "tab" => 15,
        "space" => 57,
        "backspace" => 14,
        "comma" => 51,
        "f5" => 63,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        _ => 0
      };
      if named != 0 {
        return Some(named);
      }
      let c = name.chars().next().filter(|_| name.chars().count() == 1)?;
      ROWS
        .iter()
        .find_map(|(row, first)| row.find(c).map(|i| first + i as u32))
    };
    for (kind, p, text) in &steps {
      println!("{kind} {p:?} {text}");
      if kind == "key" || kind == "type" {
        // Combos hold every key but the last; text is typed key by key
        // (':' as Shift+;).
        let combos: Vec<Vec<u32>> = if kind == "key" {
          vec![text.split('+').filter_map(code).collect()]
        } else {
          text
            .chars()
            .filter_map(|c| match c {
              ':' => Some(vec![42, 39]),
              c => code(&c.to_string()).map(|k| vec![k])
            })
            .collect()
        };
        for combo in combos {
          for &k in &combo {
            emit(&keyboard, &key(k, true))?;
          }
          for &k in combo.iter().rev() {
            emit(&keyboard, &key(k, false))?;
          }
        }
        std::thread::sleep(Duration::from_millis(900));
        continue;
      }
      let to = |x: f32, y: f32| {
        move |d: &reis::event::Device| {
          d.interface::<ei::PointerAbsolute>()
            .unwrap()
            .motion_absolute(x, y)
        }
      };
      emit(&abs, &to(p[0], p[1]))?;
      match kind.as_str() {
        "click" => {
          emit(&buttons, &press(true))?;
          emit(&buttons, &press(false))?;
        }
        "drag" => {
          emit(&buttons, &press(true))?;
          for i in 1..=20 {
            let t = i as f32 / 20.0;
            emit(
              &abs,
              &to(p[0] + (p[2] - p[0]) * t, p[1] + (p[3] - p[1]) * t)
            )?;
          }
          emit(&buttons, &press(false))?;
        }
        _ => {}
      }
      std::thread::sleep(Duration::from_millis(900));
    }
    return Ok(());
  }
  println!("move to {x},{y}");
  emit(&abs, &|d| {
    d.interface::<ei::PointerAbsolute>()
      .unwrap()
      .motion_absolute(x, y)
  })?;
  println!("click");
  for down in [true, false] {
    emit(&buttons, &|d| {
      d.interface::<ei::Button>().unwrap().button(
        0x110,
        if down {
          ei::button::ButtonState::Press
        } else {
          ei::button::ButtonState::Released
        }
      )
    })?;
  }
  println!("type a, Shift+b, Enter");
  const A: u32 = 30;
  const B: u32 = 48;
  const SHIFT: u32 = 42;
  const ENTER: u32 = 28;
  for (code, down) in [
    (A, true),
    (A, false),
    (SHIFT, true),
    (B, true),
    (B, false),
    (SHIFT, false),
    (ENTER, true),
    (ENTER, false)
  ] {
    emit(&keyboard, &key(code, down))?;
  }
  println!("scroll: one notch down, then 15 px");
  emit(&scroll, &|d| {
    d.interface::<ei::Scroll>().unwrap().scroll_discrete(0, 120)
  })?;
  emit(&scroll, &|d| {
    let s = d.interface::<ei::Scroll>().unwrap();
    s.scroll(0.0, 15.0);
    s.scroll_stop(0, 1, 0);
  })?;
  println!("Ctrl+Alt+Shift+S");
  const CTRL: u32 = 29;
  const ALT: u32 = 56;
  const S: u32 = 31;
  for (code, down) in [
    (CTRL, true),
    (ALT, true),
    (SHIFT, true),
    (S, true),
    (S, false),
    (SHIFT, false),
    (ALT, false),
    (CTRL, false)
  ] {
    emit(&keyboard, &key(code, down))?;
  }
  println!("pointer lock (Ctrl+Alt+Shift+L), relative motion 3 × (10, 5), unlock");
  const L: u32 = 38;
  let hotkey = |emit: &mut dyn FnMut(
    &reis::event::Device,
    &dyn Fn(&reis::event::Device)
  ) -> anyhow::Result<()>,
                code: u32|
   -> anyhow::Result<()> {
    for (c, down) in [
      (CTRL, true),
      (ALT, true),
      (SHIFT, true),
      (code, true),
      (code, false),
      (SHIFT, false),
      (ALT, false),
      (CTRL, false)
    ] {
      emit(&keyboard, &key(c, down))?;
    }
    Ok(())
  };
  hotkey(&mut emit, L)?;
  std::thread::sleep(Duration::from_millis(300));
  let rel = find(DeviceCapability::Pointer);
  for _ in 0..3 {
    emit(&rel, &|d| {
      d.interface::<ei::Pointer>()
        .unwrap()
        .motion_relative(10.0, 5.0)
    })?;
  }
  hotkey(&mut emit, L)?;
  println!("done");
  Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
