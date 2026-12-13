use iced::advanced::layout;
use iced::advanced::mouse;
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::operation::{self, Focusable};
use iced::advanced::widget::tree::{self, Tree};
use iced::advanced::widget::{Id, Operation, Widget};
use iced::advanced::{self, Clipboard, Layout, Shell};
use iced::border::Radius;
use iced::keyboard::{self, key::Named, Key};
use iced::{
    touch, Background, Border, Color, Element, Event, Length, Rectangle, Shadow, Size, Theme,
    Vector,
};

/// Theme-aware focus ring color provider for [`FocusableWrapper`].
pub trait FocusStyle {
    /// Returns `(outer_accent_color, inner_contrast_color)` for the focus ring.
    fn focus_ring_colors(&self) -> (Color, Color);
}

impl FocusStyle for Theme {
    fn focus_ring_colors(&self) -> (Color, Color) {
        let is_dark = self.extended_palette().is_dark;
        let bg = self.palette().background;
        let outer = if is_dark {
            Color::from_rgb(96.0 / 255.0, 165.0 / 255.0, 250.0 / 255.0)
        } else {
            Color::from_rgb(29.0 / 255.0, 78.0 / 255.0, 216.0 / 255.0)
        };
        let inner = Color { a: 0.85, ..bg };
        (outer, inner)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct FocusState {
    is_focused: bool,
}

impl Focusable for FocusState {
    fn is_focused(&self) -> bool {
        self.is_focused
    }

    fn focus(&mut self) {
        self.is_focused = true;
    }

    fn unfocus(&mut self) {
        self.is_focused = false;
    }
}

/// A generic wrapper widget that makes any child [`Element`] keyboard-focusable via
/// `Tab` / `Shift+Tab`, draws a theme-matching focus ring when focused, and dispatches
/// activation (`Space` / `Enter`) and optional `ArrowUp` / `ArrowDown` messages.
pub struct FocusableWrapper<'a, Message, Theme = iced::Theme, Renderer = iced::Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    on_activate: Option<Message>,
    on_arrow_up: Option<Message>,
    on_arrow_down: Option<Message>,
    id: Option<Id>,
    explicit_enabled: Option<bool>,
    focus_on_click: bool,
    border_radius: f32,
    ring_outset: f32,
}

/// Wraps `content` in a [`FocusableWrapper`] that emits `on_activate` on `Space` or `Enter`.
pub fn focusable<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
    on_activate: Option<Message>,
) -> FocusableWrapper<'a, Message, Theme, Renderer> {
    FocusableWrapper {
        content: content.into(),
        on_activate,
        on_arrow_up: None,
        on_arrow_down: None,
        id: None,
        explicit_enabled: None,
        focus_on_click: true,
        border_radius: 7.0,
        ring_outset: 0.0,
    }
}

impl<'a, Message, Theme, Renderer> FocusableWrapper<'a, Message, Theme, Renderer> {
    /// Sets a widget [`Id`] for programmatic focus operations.
    pub fn id(mut self, id: impl Into<Id>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Conditionally sets a widget [`Id`].
    pub fn id_maybe(mut self, id: Option<Id>) -> Self {
        self.id = id;
        self
    }

    /// Explicitly sets whether this wrapper participates in `Tab` focus traversal.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.explicit_enabled = Some(enabled);
        self
    }

    /// Sets whether clicking inside this widget's bounds moves focus to it.
    pub fn focus_on_click(mut self, focus_on_click: bool) -> Self {
        self.focus_on_click = focus_on_click;
        self
    }

    /// Sets the message emitted when `ArrowUp` is pressed while focused.
    pub fn on_arrow_up(mut self, msg: Option<Message>) -> Self {
        self.on_arrow_up = msg;
        self
    }

    /// Sets the message emitted when `ArrowDown` is pressed while focused.
    pub fn on_arrow_down(mut self, msg: Option<Message>) -> Self {
        self.on_arrow_down = msg;
        self
    }

    /// Sets the corner radius of the focus ring.
    pub fn border_radius(mut self, radius: f32) -> Self {
        self.border_radius = radius;
        self
    }

    /// Expands the focus ring outward from the child bounds by `outset` logical pixels.
    pub fn ring_outset(mut self, outset: f32) -> Self {
        self.ring_outset = outset;
        self
    }

    fn is_enabled(&self) -> bool {
        self.explicit_enabled.unwrap_or_else(|| {
            self.on_activate.is_some()
                || self.on_arrow_up.is_some()
                || self.on_arrow_down.is_some()
        })
    }
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for FocusableWrapper<'a, Message, Theme, Renderer>
where
    Message: Clone + 'a,
    Theme: FocusStyle + 'a,
    Renderer: advanced::Renderer + 'a,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FocusState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(FocusState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<FocusState>();
        if self.is_enabled() {
            operation.focusable(self.id.as_ref(), layout.bounds(), state);
        } else {
            state.is_focused = false;
        }
        operation.traverse(&mut |op| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                op,
            );
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if !self.is_enabled() {
            tree.state.downcast_mut::<FocusState>().is_focused = false;
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            return;
        }

        let is_press = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. })
        );
        let is_over = cursor.is_over(layout.bounds());

        // Clear focus on clicks outside bounds even if an earlier sibling captured the click.
        if is_press && !is_over {
            let state = tree.state.downcast_mut::<FocusState>();
            if state.is_focused {
                state.is_focused = false;
                shell.request_redraw();
            }
        }

        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );

        if is_press && is_over && self.focus_on_click {
            let state = tree.state.downcast_mut::<FocusState>();
            if !state.is_focused {
                state.is_focused = true;
                shell.request_redraw();
            }
        }

        if shell.is_event_captured() {
            return;
        }

        if let Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event {
            let state = tree.state.downcast_ref::<FocusState>();
            if state.is_focused
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.logo()
            {
                match key {
                    Key::Named(Named::Enter | Named::Space) => {
                        if let Some(msg) = &self.on_activate {
                            shell.publish(msg.clone());
                            shell.capture_event();
                        }
                    }
                    Key::Character(c) if c.as_str() == " " => {
                        if let Some(msg) = &self.on_activate {
                            shell.publish(msg.clone());
                            shell.capture_event();
                        }
                    }
                    Key::Named(Named::ArrowUp) => {
                        if let Some(msg) = &self.on_arrow_up {
                            shell.publish(msg.clone());
                            shell.capture_event();
                        }
                    }
                    Key::Named(Named::ArrowDown) => {
                        if let Some(msg) = &self.on_arrow_down {
                            shell.publish(msg.clone());
                            shell.capture_event();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );

        if self.is_enabled() && tree.state.downcast_ref::<FocusState>().is_focused {
            let (outer_color, inner_color) = theme.focus_ring_colors();
            let base = layout.bounds();
            let outer_bounds = Rectangle {
                x: base.x - self.ring_outset,
                y: base.y - self.ring_outset,
                width: base.width + self.ring_outset * 2.0,
                height: base.height + self.ring_outset * 2.0,
            };
            let outer_radius = (self.border_radius + self.ring_outset).max(0.0);

            let inner_bounds = Rectangle {
                x: outer_bounds.x + 2.0,
                y: outer_bounds.y + 2.0,
                width: outer_bounds.width - 4.0,
                height: outer_bounds.height - 4.0,
            };
            if inner_bounds.width > 0.0 && inner_bounds.height > 0.0 {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: inner_bounds,
                        border: Border {
                            color: inner_color,
                            width: 1.0,
                            radius: Radius::from((outer_radius - 2.0).max(0.0)),
                        },
                        shadow: Shadow::default(),
                        snap: true,
                    },
                    Background::Color(Color::TRANSPARENT),
                );
            }

            renderer.fill_quad(
                renderer::Quad {
                    bounds: outer_bounds,
                    border: Border {
                        color: outer_color,
                        width: 2.0,
                        radius: Radius::from(outer_radius),
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                Background::Color(Color::TRANSPARENT),
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<FocusableWrapper<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: Clone + 'a,
    Theme: FocusStyle + 'a,
    Renderer: advanced::Renderer + 'a,
{
    fn from(wrapper: FocusableWrapper<'a, Message, Theme, Renderer>) -> Self {
        Self::new(wrapper)
    }
}

/// Blocks keyboard events and focus operations from reaching background UI layers while an
/// overlay (modal dialog or app menu) is active, preserving child widget state across toggles.
pub struct FocusGate<'a, Message, Theme = iced::Theme, Renderer = iced::Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    blocked: bool,
}

/// Wraps `content` in a [`FocusGate`] controlled by `blocked`.
pub fn focus_gate<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
    blocked: bool,
) -> FocusGate<'a, Message, Theme, Renderer> {
    FocusGate {
        content: content.into(),
        blocked,
    }
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for FocusGate<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: advanced::Renderer + 'a,
{
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.blocked {
            let mut unfocus = operation::focusable::unfocus::<()>();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut unfocus,
            );
            return;
        }
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if self.blocked && matches!(event, Event::Keyboard(_) | Event::InputMethod(_)) {
            return;
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<FocusGate<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: advanced::Renderer + 'a,
{
    fn from(gate: FocusGate<'a, Message, Theme, Renderer>) -> Self {
        Self::new(gate)
    }
}
