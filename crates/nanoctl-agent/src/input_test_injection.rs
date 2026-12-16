//! Test-only injection backend. No display connection or physical input.
use super::*;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    MoveTo(i32, i32),
    MoveBy(i32, i32),
    Button(Button, Direction),
    Wheel(f64, Axis),
    Key(Direction),
}

pub(crate) type Mock = Arc<dyn Fn(Event) + Send + Sync>;

pub(crate) enum InputInjector {
    Native(Box<Enigo>),
    Mock(Mock),
}

impl InputInjector {
    pub(crate) fn mock(&self) -> Option<Mock> {
        match self {
            Self::Mock(mock) => Some(mock.clone()),
            Self::Native(_) => None,
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub(super) fn button(
        &mut self,
        button: Button,
        direction: Direction,
    ) -> enigo::InputResult<()> {
        match self {
            Self::Native(enigo) => enigo.button(button, direction),
            Self::Mock(mock) => {
                mock(Event::Button(button, direction));
                Ok(())
            }
        }
    }

    pub(super) fn key(&mut self, key: Key, direction: Direction) -> enigo::InputResult<()> {
        match self {
            Self::Native(enigo) => enigo.key(key, direction),
            Self::Mock(mock) => {
                mock(Event::Key(direction));
                Ok(())
            }
        }
    }

    pub(super) fn text(&mut self, text: &str) -> enigo::InputResult<()> {
        match self {
            Self::Native(enigo) => enigo.text(text),
            Self::Mock(_) => panic!("unexpected text injection"),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub(super) fn move_mouse(
        &mut self,
        x: i32,
        y: i32,
        coordinate: Coordinate,
    ) -> enigo::InputResult<()> {
        match self {
            Self::Native(enigo) => enigo.move_mouse(x, y, coordinate),
            Self::Mock(_) => panic!("mock motion must use the controller injection hook"),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub(super) fn scroll(&mut self, length: i32, axis: Axis) -> enigo::InputResult<()> {
        match self {
            Self::Native(enigo) => enigo.scroll(length, axis),
            Self::Mock(_) => panic!("mock wheel must use the controller injection hook"),
        }
    }
}

impl InputController {
    pub(crate) fn with_mock_injection(mock: Mock) -> Self {
        Self {
            enigo: InputInjector::Mock(mock),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            held_keys: HashSet::new(),
            repeat_keys: HashMap::new(),
            held_buttons: HeldButtons::default(),
            sequenced: Default::default(),
            last_physical_input: Instant::now(),
            gamepads: Default::default(),
            stateless_input_injection: Arc::new(std::sync::Mutex::new(())),
            #[cfg(target_os = "macos")]
            mac_pointer_state: mac_send::MacPointerState::default(),
            #[cfg(not(target_os = "windows"))]
            scroll_remainder_x: 0.0,
            #[cfg(not(target_os = "windows"))]
            scroll_remainder_y: 0.0,
        }
    }

    pub(crate) fn select_mock_display(&mut self) {
        self.set_display_geometry(1920, 0, 2560, 1440);
    }

    pub(crate) fn mock_injection(&self) -> Option<Mock> {
        self.enigo.mock()
    }
}
