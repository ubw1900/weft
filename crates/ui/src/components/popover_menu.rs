use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use gpui::{
    Anchor, AnimationStart, AnyElement, AnyView, App, Bounds, DismissEvent, DispatchPhase, Element,
    ElementId, ElementInvalidator, Entity, Focusable as _, GlobalElementId, HitboxBehavior,
    HitboxId, InteractiveElement, IntoElement, LayoutId, Length, ManagedView, MouseDownEvent,
    OpacityAnimation, ParentElement, Pixels, Point, Style, Task, TranslationAnimation, Window,
    anchored, deferred, div, point, prelude::FluentBuilder, px, size,
};

const OPEN_DURATION: Duration = Duration::from_millis(180);
/// Shorter than opening, so dismissing never feels like waiting.
const CLOSE_DURATION: Duration = Duration::from_millis(120);
/// How far an animated menu travels from, and back toward, its trigger.
const TRAVEL: Pixels = px(6.);

/// Redraws the popover where it was last painted, once its menu opens or closes.
type MenuRedraw = Rc<RefCell<Option<ElementInvalidator>>>;

use crate::{ButtonLike, prelude::*};

pub trait PopoverTrigger: IntoElement + Clickable + Toggleable + 'static {}

impl<T: IntoElement + Clickable + Toggleable + 'static> PopoverTrigger for T {}

pub trait PopoverMouseDownTrigger: PopoverTrigger {
    fn on_popover_mouse_down(
        self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self;
}

impl PopoverMouseDownTrigger for ButtonLike {
    fn on_popover_mouse_down(
        self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_mouse_down(handler)
    }
}

impl<T: Clickable> Clickable for gpui::AnimationElement<T>
where
    T: Clickable + 'static,
{
    fn on_click(
        self,
        handler: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.map_element(|e| e.on_click(handler))
    }

    fn cursor_style(self, cursor_style: gpui::CursorStyle) -> Self {
        self.map_element(|e| e.cursor_style(cursor_style))
    }
}

impl<T: Toggleable> Toggleable for gpui::AnimationElement<T>
where
    T: Toggleable + 'static,
{
    fn toggle_state(self, selected: bool) -> Self {
        self.map_element(|e| e.toggle_state(selected))
    }
}

pub struct PopoverMenuHandle<M>(Rc<RefCell<Option<PopoverMenuHandleState<M>>>>);

impl<M> Clone for PopoverMenuHandle<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M> Default for PopoverMenuHandle<M> {
    fn default() -> Self {
        Self(Rc::default())
    }
}

struct PopoverMenuHandleState<M> {
    menu_builder: Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<M>>>,
    menu: Rc<RefCell<Option<Entity<M>>>>,
    pending_focus: Rc<Cell<bool>>,
    redraw: MenuRedraw,
    on_open: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
}

impl<M: ManagedView> PopoverMenuHandle<M> {
    pub fn show(&self, window: &mut Window, cx: &mut App) {
        if let Some(state) = self.0.borrow().as_ref() {
            show_menu(
                &state.menu_builder,
                &state.menu,
                &state.pending_focus,
                &state.redraw,
                state.on_open.clone(),
                window,
                cx,
            );
        }
    }

    pub fn hide(&self, cx: &mut App) {
        if let Some(state) = self.0.borrow().as_ref()
            && let Some(menu) = state.menu.borrow().as_ref()
        {
            menu.update(cx, |_, cx| cx.emit(DismissEvent));
        }
    }

    pub fn toggle(&self, window: &mut Window, cx: &mut App) {
        if let Some(state) = self.0.borrow().as_ref() {
            if state.menu.borrow().is_some() {
                self.hide(cx);
            } else {
                self.show(window, cx);
            }
        }
    }

    pub fn is_deployed(&self) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|state| state.menu.borrow().as_ref().is_some())
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.0.borrow().as_ref().is_some_and(|state| {
            state
                .menu
                .borrow()
                .as_ref()
                .is_some_and(|model| model.focus_handle(cx).is_focused(window))
        })
    }

    pub fn refresh_menu(
        &self,
        window: &mut Window,
        cx: &mut App,
        new_menu_builder: Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<M>>>,
    ) {
        let show_menu = if let Some(state) = self.0.borrow_mut().as_mut() {
            state.menu_builder = new_menu_builder;
            state.menu.borrow().is_some()
        } else {
            false
        };

        if show_menu {
            self.show(window, cx);
        }
    }
}

pub struct PopoverMenu<M: ManagedView> {
    id: ElementId,
    child_builder: Option<
        Box<
            dyn FnOnce(
                    Rc<RefCell<Option<Entity<M>>>>,
                    Rc<Cell<bool>>,
                    MenuRedraw,
                    Option<Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<M>> + 'static>>,
                ) -> AnyElement
                + 'static,
        >,
    >,
    menu_builder: Option<Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<M>> + 'static>>,
    anchor: Anchor,
    attach: Option<Anchor>,
    attachment_bounds: Option<Rc<Cell<Option<Bounds<Pixels>>>>>,
    offset: Option<Point<Pixels>>,
    trigger_handle: Option<PopoverMenuHandle<M>>,
    on_open: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    full_width: bool,
    animated: bool,
}

impl<M: ManagedView> PopoverMenu<M> {
    /// Returns a new [`PopoverMenu`].
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            child_builder: None,
            menu_builder: None,
            anchor: Anchor::TopLeft,
            attach: None,
            attachment_bounds: None,
            offset: None,
            trigger_handle: None,
            on_open: None,
            full_width: false,
            animated: false,
        }
    }

    /// Fades and slides the menu away from its trigger as it opens, and back as it closes.
    pub fn animated(mut self, animated: bool) -> Self {
        self.animated = animated;
        self
    }

    pub fn full_width(mut self, full_width: bool) -> Self {
        self.full_width = full_width;
        self
    }

    pub fn menu(
        mut self,
        f: impl Fn(&mut Window, &mut App) -> Option<Entity<M>> + 'static,
    ) -> Self {
        self.menu_builder = Some(Rc::new(f));
        self
    }

    pub fn with_handle(mut self, handle: PopoverMenuHandle<M>) -> Self {
        self.trigger_handle = Some(handle);
        self
    }

    pub fn trigger<T: PopoverTrigger>(mut self, t: T) -> Self {
        let on_open = self.on_open.clone();
        self.child_builder = Some(Box::new(move |menu, pending_focus, redraw, builder| {
            let open = menu.borrow().is_some();
            t.toggle_state(open)
                .when_some(builder, |el, builder| {
                    el.on_click(move |_event, window, cx| {
                        show_menu(
                            &builder,
                            &menu,
                            &pending_focus,
                            &redraw,
                            on_open.clone(),
                            window,
                            cx,
                        )
                    })
                })
                .into_any_element()
        }));
        self
    }

    pub fn trigger_on_mouse_down<T: PopoverMouseDownTrigger>(mut self, trigger: T) -> Self {
        let on_open = self.on_open.clone();
        self.child_builder = Some(Box::new(move |menu, pending_focus, redraw, builder| {
            let open = menu.borrow().is_some();
            trigger
                .toggle_state(open)
                .when_some(builder, |trigger, builder| {
                    let open_menu = Rc::new(move |window: &mut Window, cx: &mut App| {
                        show_menu(
                            &builder,
                            &menu,
                            &pending_focus,
                            &redraw,
                            on_open.clone(),
                            window,
                            cx,
                        )
                    });
                    trigger
                        .on_popover_mouse_down({
                            let open_menu = open_menu.clone();
                            move |_, window, cx| open_menu(window, cx)
                        })
                        .on_click(move |event, window, cx| {
                            if !matches!(event, gpui::ClickEvent::Mouse(_)) {
                                open_menu(window, cx);
                            }
                        })
                })
                .into_any_element()
        }));
        self
    }

    pub fn trigger_on_mouse_down_with_tooltip<T: PopoverMouseDownTrigger + ButtonCommon>(
        mut self,
        trigger: T,
        tooltip_builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self {
        let on_open = self.on_open.clone();
        self.child_builder = Some(Box::new(move |menu, pending_focus, redraw, builder| {
            let open = menu.borrow().is_some();
            trigger
                .toggle_state(open)
                .when_some(builder, |trigger, builder| {
                    let open_menu = Rc::new(move |window: &mut Window, cx: &mut App| {
                        show_menu(
                            &builder,
                            &menu,
                            &pending_focus,
                            &redraw,
                            on_open.clone(),
                            window,
                            cx,
                        )
                    });
                    trigger
                        .on_popover_mouse_down({
                            let open_menu = open_menu.clone();
                            move |_, window, cx| open_menu(window, cx)
                        })
                        .on_click(move |event, window, cx| {
                            if !matches!(event, gpui::ClickEvent::Mouse(_)) {
                                open_menu(window, cx);
                            }
                        })
                        .when(!open, |trigger| trigger.tooltip(tooltip_builder))
                })
                .into_any_element()
        }));
        self
    }

    /// This method prevents the trigger button tooltip from being seen when the menu is open.
    pub fn trigger_with_tooltip<T: PopoverTrigger + ButtonCommon>(
        mut self,
        t: T,
        tooltip_builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self {
        let on_open = self.on_open.clone();
        self.child_builder = Some(Box::new(move |menu, pending_focus, redraw, builder| {
            let open = menu.borrow().is_some();
            t.toggle_state(open)
                .when_some(builder, |el, builder| {
                    el.on_click(move |_, window, cx| {
                        show_menu(
                            &builder,
                            &menu,
                            &pending_focus,
                            &redraw,
                            on_open.clone(),
                            window,
                            cx,
                        )
                    })
                    .when(!open, |t| {
                        t.tooltip(move |window, cx| tooltip_builder(window, cx))
                    })
                })
                .into_any_element()
        }));
        self
    }

    /// Defines which corner of the menu to anchor to the attachment point.
    /// By default, it uses the cursor position. Also see the `attach` method.
    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// Defines which corner of the handle to attach the menu's anchor to. If the menu doesn't
    /// fit on that side of the handle, it opens on the other side.
    pub fn attach(mut self, attach: Anchor) -> Self {
        self.attach = Some(attach);
        self
    }

    /// Positions the menu against a container instead of the trigger, without changing its hitbox.
    pub fn attachment_bounds(mut self, bounds: Rc<Cell<Option<Bounds<Pixels>>>>) -> Self {
        self.attachment_bounds = Some(bounds);
        self
    }

    /// Offsets the position of the content by that many pixels.
    pub fn offset(mut self, offset: Point<Pixels>) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Attaches something upon opening the menu.
    pub fn on_open(mut self, on_open: Rc<dyn Fn(&mut Window, &mut App)>) -> Self {
        self.on_open = Some(on_open);
        self
    }

    fn resolved_attach(&self) -> Anchor {
        self.attach
            .unwrap_or(self.attach.unwrap_or(match self.anchor {
                Anchor::TopLeft => Anchor::BottomLeft,
                Anchor::TopCenter => Anchor::BottomCenter,
                Anchor::TopRight => Anchor::BottomRight,
                Anchor::BottomLeft => Anchor::TopLeft,
                Anchor::BottomCenter => Anchor::TopCenter,
                Anchor::BottomRight => Anchor::TopRight,
                Anchor::LeftCenter => Anchor::LeftCenter,
                Anchor::RightCenter => Anchor::RightCenter,
            }))
    }

    fn resolved_offset(&self, window: &mut Window) -> Point<Pixels> {
        self.offset.unwrap_or_else(|| {
            // Default offset = 4px padding + 1px border
            let offset = rems_from_px(5_f32) * window.rem_size();
            match self.anchor {
                Anchor::TopRight | Anchor::BottomRight | Anchor::RightCenter => {
                    point(offset, px(0.))
                }
                Anchor::TopLeft | Anchor::BottomLeft | Anchor::LeftCenter => point(-offset, px(0.)),
                Anchor::TopCenter | Anchor::BottomCenter => point(px(0.), px(0.)),
            }
        })
    }
}

fn show_menu<M: ManagedView>(
    builder: &Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<M>>>,
    menu: &Rc<RefCell<Option<Entity<M>>>>,
    pending_focus: &Rc<Cell<bool>>,
    redraw: &MenuRedraw,
    on_open: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    window: &mut Window,
    cx: &mut App,
) {
    let previous_focus_handle = window.focused(cx);
    let Some(new_menu) = (builder)(window, cx) else {
        return;
    };
    let menu2 = menu.clone();
    let redraw2 = redraw.clone();

    window
        .subscribe(&new_menu, cx, move |modal, _: &DismissEvent, window, cx| {
            if modal.focus_handle(cx).contains_focused(window, cx)
                && let Some(previous_focus_handle) = previous_focus_handle.as_ref()
            {
                window.focus(previous_focus_handle, cx);
            }
            *menu2.borrow_mut() = None;
            redraw_popover(&redraw2, window, cx);
        })
        .detach();

    pending_focus.set(true);
    *menu.borrow_mut() = Some(new_menu);
    redraw_popover(redraw, window, cx);

    if let Some(on_open) = on_open {
        on_open(window, cx);
    }
}

/// Redraws the popover, which draws its menu, where it was last painted: its list row or view.
/// Refreshing the window instead would rebuild every view and list row in it.
fn redraw_popover(redraw: &MenuRedraw, window: &mut Window, cx: &mut App) {
    match &*redraw.borrow() {
        Some(redraw) => redraw.invalidate(cx),
        // Not painted yet, so nothing narrower knows where it shows.
        None => window.refresh(),
    }
}

struct TransitionState<T> {
    content: T,
    opening: bool,
    opacity: OpacityAnimation,
    /// Offsets are distances toward the trigger, whichever side of it the menu is on.
    translation: TranslationAnimation,
    /// Removes the content once it has closed.
    _close_task: Option<Task<()>>,
}

impl<T> TransitionState<T> {
    /// Continues from where `previous` is now, so reversing midway doesn't jump.
    fn new(content: T, opening: bool, previous: Option<&Self>, window: &Window) -> Self {
        let now = window.frame_time();
        let (from_opacity, from_offset) = previous.map_or((0., TRAVEL), |previous| {
            (
                previous.opacity.value(now),
                previous.translation.value(now).y,
            )
        });
        let (duration, to_opacity, to_offset) = if opening {
            (OPEN_DURATION, 1., px(0.))
        } else {
            (CLOSE_DURATION, 0., TRAVEL)
        };
        Self {
            content,
            opening,
            opacity: OpacityAnimation {
                start: now,
                duration,
                from_progress: 0.,
                from_opacity,
                to_opacity,
            },
            translation: TranslationAnimation {
                start: AnimationStart::default(),
                duration,
                from: point(px(0.), from_offset),
                to: point(px(0.), to_offset),
                easing: |progress| 1. - (1. - progress).powi(3),
            },
            _close_task: None,
        }
    }

    fn is_running(&self, window: &Window) -> bool {
        let now = window.frame_time();
        now < self.opacity.start + self.opacity.duration
            || self
                .translation
                .start
                .get()
                .is_none_or(|start| now < start + self.translation.duration)
    }
}

/// Fades and slides popover content in and out, keeping it drawn while it closes.
pub struct PopoverTransition<T>(Rc<RefCell<Option<TransitionState<T>>>>);

impl<T> Clone for PopoverTransition<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Default for PopoverTransition<T> {
    fn default() -> Self {
        Self(Rc::default())
    }
}

impl<T: Clone + 'static> PopoverTransition<T> {
    /// Starts a transition if `content` appeared or went away since the last frame, and returns
    /// the content to draw, which while closing is the last one. `on_closed` must redraw it.
    pub fn update(
        &self,
        content: Option<T>,
        animated: bool,
        on_closed: impl FnOnce(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<T> {
        let mut transition = self.0.borrow_mut();
        if !animated || cx.reduce_motion() {
            *transition = None;
            return content;
        }

        match content {
            Some(content) => {
                match transition.as_mut() {
                    Some(transition) if transition.opening => {
                        transition.content = content.clone();
                    }
                    _ => {
                        let opening = TransitionState::new(
                            content.clone(),
                            true,
                            transition.as_ref(),
                            window,
                        );
                        *transition = Some(opening);
                    }
                }
                Some(content)
            }
            None => {
                if let Some(open) = transition.as_ref().filter(|transition| transition.opening) {
                    let mut closing =
                        TransitionState::new(open.content.clone(), false, Some(open), window);
                    let state = Rc::downgrade(&self.0);
                    closing._close_task = Some(window.spawn(cx, async move |cx| {
                        cx.background_executor().timer(CLOSE_DURATION).await;
                        cx.update(|window, cx| {
                            if let Some(state) = state.upgrade() {
                                let closed = state.borrow_mut().take();
                                drop(closed);
                                on_closed(window, cx);
                            }
                        })
                        .ok();
                    }));
                    *transition = Some(closing);
                }
                transition
                    .as_ref()
                    .map(|transition| transition.content.clone())
            }
        }
    }

    /// Draws `child`, the rendered content, at the current step of the transition. It moves
    /// relative to `trigger_bounds`, or is taken to be above its trigger without them.
    pub fn render(
        &self,
        child: impl IntoElement,
        trigger_bounds: Option<Bounds<Pixels>>,
        window: &Window,
    ) -> AnyElement {
        let transition = self.0.borrow();
        let is_closing = transition
            .as_ref()
            .is_some_and(|transition| !transition.opening);
        let is_running = transition
            .as_ref()
            .is_some_and(|transition| transition.is_running(window));
        if is_running && !window.has_compositor() {
            window.request_animation_frame_for_presentation();
        }
        let content = div()
            .occlude()
            .child(child)
            // Content on its way out must not react to the mouse.
            .when(is_closing, |content| {
                content
                    .relative()
                    .child(div().absolute().inset_0().occlude())
            });
        match transition.as_ref() {
            Some(transition) if is_closing || is_running => TransitioningMenu {
                child: content.into_any_element(),
                opacity: transition.opacity,
                translation: transition.translation.clone(),
                trigger_bounds,
            }
            .into_any_element(),
            _ => content.into_any_element(),
        }
    }
}

/// Paints a menu in transition, leaving its layout and hitboxes in place.
struct TransitioningMenu {
    child: AnyElement,
    opacity: OpacityAnimation,
    translation: TranslationAnimation,
    trigger_bounds: Option<Bounds<Pixels>>,
}

impl Element for TransitioningMenu {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // The menu may have flipped to the other side of its trigger to fit the window, which
        // only its final bounds tell.
        let is_above = self
            .trigger_bounds
            .is_none_or(|trigger| bounds.center().y < trigger.center().y);
        let mut translation = self.translation.clone();
        if !is_above {
            translation.from.y = -translation.from.y;
            translation.to.y = -translation.to.y;
        }
        window.with_compositor_translation(translation, |window| {
            window.with_compositor_opacity(self.opacity, |window| self.child.paint(window, cx))
        });
    }
}

pub struct PopoverMenuElementState<M> {
    menu: Rc<RefCell<Option<Entity<M>>>>,
    pending_focus: Rc<Cell<bool>>,
    redraw: MenuRedraw,
    transition: PopoverTransition<Entity<M>>,
    child_bounds: Option<Bounds<Pixels>>,
}

impl<M> Clone for PopoverMenuElementState<M> {
    fn clone(&self) -> Self {
        Self {
            menu: Rc::clone(&self.menu),
            pending_focus: Rc::clone(&self.pending_focus),
            redraw: Rc::clone(&self.redraw),
            transition: self.transition.clone(),
            child_bounds: self.child_bounds,
        }
    }
}

impl<M> Default for PopoverMenuElementState<M> {
    fn default() -> Self {
        Self {
            menu: Rc::default(),
            pending_focus: Rc::default(),
            redraw: Rc::default(),
            transition: PopoverTransition::default(),
            child_bounds: None,
        }
    }
}

pub struct PopoverMenuFrameState<M: ManagedView> {
    child_layout_id: Option<LayoutId>,
    child_element: Option<AnyElement>,
    menu_element: Option<AnyElement>,
    menu_handle: Rc<RefCell<Option<Entity<M>>>>,
    pending_focus: Rc<Cell<bool>>,
    redraw: MenuRedraw,
}

impl<M: ManagedView> Element for PopoverMenu<M> {
    type RequestLayoutState = PopoverMenuFrameState<M>;
    type PrepaintState = Option<HitboxId>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        window.with_element_state(
            global_id.unwrap(),
            |element_state: Option<PopoverMenuElementState<M>>, window| {
                let element_state = element_state.unwrap_or_default();
                let mut menu_layout_id = None;

                let menu = element_state.menu.borrow().clone();
                let redraw = element_state.redraw.clone();
                let menu = element_state.transition.update(
                    menu,
                    self.animated,
                    move |window, cx| redraw_popover(&redraw, window, cx),
                    window,
                    cx,
                );
                let menu_element = menu.map(|menu| {
                    let offset = self.resolved_offset(window);
                    let anchored = anchored()
                        .snap_to_window_with_margin(px(8.))
                        .anchor(self.anchor);
                    let attachment_bounds = self.attachment_bounds.as_ref()
                        .and_then(|bounds| bounds.get())
                        .or(element_state.child_bounds);
                    let anchored = match attachment_bounds {
                        // The offset is doubled on purpose. This used to add it twice, and
                        // callers picked their offsets with that in mind.
                        Some(child_bounds) => anchored
                            .attach(child_bounds, self.resolved_attach())
                            .offset(offset + offset),
                        None => anchored.offset(offset),
                    };
                    let content =
                        element_state
                            .transition
                            .render(menu, attachment_bounds, window);
                    let mut element = deferred(anchored.child(content))
                        .with_priority(1)
                        .into_any();

                    menu_layout_id = Some(element.request_layout(window, cx));
                    element
                });

                let mut child_element = self.child_builder.take().map(|child_builder| {
                    (child_builder)(
                        element_state.menu.clone(),
                        element_state.pending_focus.clone(),
                        element_state.redraw.clone(),
                        self.menu_builder.clone(),
                    )
                });

                if let Some(trigger_handle) = self.trigger_handle.take()
                    && let Some(menu_builder) = self.menu_builder.clone()
                {
                    *trigger_handle.0.borrow_mut() = Some(PopoverMenuHandleState {
                        menu_builder,
                        menu: element_state.menu.clone(),
                        pending_focus: element_state.pending_focus.clone(),
                        redraw: element_state.redraw.clone(),
                        on_open: self.on_open.clone(),
                    });
                }

                let child_layout_id = child_element
                    .as_mut()
                    .map(|child_element| child_element.request_layout(window, cx));

                let mut style = Style::default();
                if self.full_width {
                    style.size = size(relative(1.).into(), Length::Auto);
                }

                let layout_id = window.request_layout(
                    style,
                    menu_layout_id.into_iter().chain(child_layout_id),
                    cx,
                );

                (
                    (
                        layout_id,
                        PopoverMenuFrameState {
                            child_element,
                            child_layout_id,
                            menu_element,
                            menu_handle: element_state.menu.clone(),
                            pending_focus: element_state.pending_focus.clone(),
                            redraw: element_state.redraw.clone(),
                        },
                    ),
                    element_state,
                )
            },
        )
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<HitboxId> {
        if let Some(child) = request_layout.child_element.as_mut() {
            child.prepaint(window, cx);
        }

        if let Some(menu) = request_layout.menu_element.as_mut() {
            menu.prepaint(window, cx);
        }

        request_layout.child_layout_id.map(|layout_id| {
            let bounds = window.layout_bounds(layout_id);
            window.with_element_state(global_id.unwrap(), |element_state, window| {
                let mut element_state: PopoverMenuElementState<M> = element_state.unwrap();
                // Layout anchored the open menu to the previous frame's trigger bounds.
                if element_state.child_bounds != Some(bounds) && element_state.menu.borrow().is_some()
                {
                    window.request_animation_frame();
                }
                element_state.child_bounds = Some(bounds);
                ((), element_state)
            });

            window.insert_hitbox(bounds, HitboxBehavior::Normal).id
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _: Bounds<gpui::Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        child_hitbox: &mut Option<HitboxId>,
        window: &mut Window,
        cx: &mut App,
    ) {
        *request_layout.redraw.borrow_mut() = Some(window.element_invalidator());
        if let Some(mut child) = request_layout.child_element.take() {
            child.paint(window, cx);
        }

        if let Some(mut menu) = request_layout.menu_element.take() {
            menu.paint(window, cx);

            if request_layout.pending_focus.replace(false) {
                let menu_handle = request_layout.menu_handle.clone();
                let painted_menu_id = menu_handle.borrow().as_ref().map(Entity::entity_id);
                // Defer until this draw installs the menu's focus path, without waiting two frames.
                window.defer(cx, move |window, cx| {
                    if let Some(menu) = menu_handle.borrow().as_ref()
                        && Some(menu.entity_id()) == painted_menu_id
                    {
                        window.focus(&menu.focus_handle(cx), cx);
                    }
                });
            }

            // While the menu is closing, the trigger opens it again.
            if let Some(child_hitbox) = *child_hitbox
                && request_layout.menu_handle.borrow().is_some()
            {
                let menu_handle = request_layout.menu_handle.clone();
                // Mouse-downing outside the menu dismisses it, so we don't
                // want a click on the toggle to re-open it.
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && child_hitbox.is_hovered(window) {
                        if let Some(menu) = menu_handle.borrow().as_ref() {
                            menu.update(cx, |_, cx| {
                                cx.emit(DismissEvent);
                            });
                        }
                        cx.stop_propagation();
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{EventEmitter, FocusHandle, Focusable, TestAppContext, VisualTestContext};

    use super::*;
    use crate::Button;

    struct TestMenu {
        focus_handle: FocusHandle,
    }

    impl EventEmitter<DismissEvent> for TestMenu {}

    impl Focusable for TestMenu {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for TestMenu {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.focus_handle)
                .debug_selector(|| "MENU".into())
                .w(px(200.))
                .h(px(100.))
        }
    }

    struct PopoverTestView {
        handle: PopoverMenuHandle<TestMenu>,
        top: Pixels,
        animated: bool,
    }

    impl Render for PopoverTestView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div()
                    .absolute()
                    .left(px(100.))
                    .top(self.top)
                    .debug_selector(|| "TRIGGER".into())
                    .child(
                        PopoverMenu::new("popover")
                            .trigger(Button::new("trigger", "Open"))
                            .menu(|_, cx| {
                                Some(cx.new(|cx| TestMenu {
                                    focus_handle: cx.focus_handle(),
                                }))
                            })
                            .with_handle(self.handle.clone())
                            .animated(self.animated),
                    ),
            )
        }
    }

    #[gpui::test]
    fn popover_opens_below_its_trigger_or_above_when_it_does_not_fit(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        for (top, opens_above) in [(px(40.), false), (px(560.), true)] {
            let handle = PopoverMenuHandle::default();
            let window = cx.open_window(size(px(800.), px(600.)), |_, _| PopoverTestView {
                handle: handle.clone(),
                top,
                animated: false,
            });
            cx.run_until_parked();
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.update(|window, cx| handle.show(window, cx));
            for _ in 0..3 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }

            let trigger = cx.debug_bounds("TRIGGER").expect("trigger bounds");
            let menu = cx.debug_bounds("MENU").expect("menu bounds");
            let offset = cx.update(|window, _| rems_from_px(5_f32) * window.rem_size());
            let top = if opens_above {
                trigger.top() - menu.size.height
            } else {
                trigger.bottom()
            };
            assert_eq!(
                menu.origin,
                point(trigger.left() - offset - offset, top),
                "trigger: {trigger:?}, menu: {menu:?}"
            );
        }
    }

    #[gpui::test]
    fn animated_popover_stays_until_closed_and_can_reopen_midway(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        for (reduce_motion, reopen) in [(false, false), (false, true), (true, false)] {
            cx.update(|cx| cx.set_reduce_motion(reduce_motion));
            let handle = PopoverMenuHandle::default();
            let window = cx.open_window(size(px(800.), px(600.)), |_, _| PopoverTestView {
                handle: handle.clone(),
                top: px(40.),
                animated: true,
            });
            cx.run_until_parked();
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            let draw = |cx: &mut VisualTestContext| {
                cx.update(|window, cx| {
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
            };
            draw(&mut cx);
            cx.update(|window, cx| handle.show(window, cx));
            draw(&mut cx);
            assert!(cx.debug_bounds("MENU").is_some());

            cx.update(|_, cx| handle.hide(cx));
            draw(&mut cx);
            assert!(!handle.is_deployed());
            assert_eq!(cx.debug_bounds("MENU").is_some(), !reduce_motion);

            if reopen {
                let trigger = cx.debug_bounds("TRIGGER").expect("trigger bounds");
                cx.simulate_click(trigger.center(), gpui::Modifiers::default());
                draw(&mut cx);
                assert!(handle.is_deployed());
            }
            cx.executor().advance_clock(CLOSE_DURATION * 2);
            cx.run_until_parked();
            draw(&mut cx);
            assert_eq!(cx.debug_bounds("MENU").is_some(), reopen);
        }
    }
}
