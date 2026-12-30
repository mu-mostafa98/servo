/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::str::DOMString;
use style::attr::AttrValue;
use style::parser::ParserContext;
use style::properties::{PropertyDeclaration, PropertyId, SourcePropertyDeclaration, longhands};
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style::values::generics::NonNegative;
use style::values::specified;
use style_traits::ParsingMode;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::HTMLOrSVGOrMathMLElementBinding::FocusOptions;
use crate::dom::bindings::codegen::Bindings::SVGElementBinding::SVGElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot, LayoutDom, MutNullableDom};
use crate::dom::css::cssstyledeclaration::{
    CSSModificationAccess, CSSStyleDeclaration, CSSStyleOwner,
};
use crate::dom::document::Document;
use crate::dom::document::focus::FocusableArea;
use crate::dom::domstringmap::DOMStringMap;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::node::focus::FocusTrigger;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeDamage, NodeTraits};
use crate::dom::svg::svgcircleelement::SVGCircleElement;
use crate::dom::svg::svgellipseelement::SVGEllipseElement;
use crate::dom::svg::svgimageelement::SVGImageElement;
use crate::dom::svg::svgpathelement::SVGPathElement;
use crate::dom::svg::svgrectelement::SVGRectElement;
use crate::dom::svg::svgsvgelement::SVGSVGElement;
use crate::dom::svg::svgtextelement::SVGTextElement;
use crate::dom::svg::svgtspanelement::SVGTSpanElement;
use crate::dom::window::scrolling_box::{ScrollAxisState, ScrollRequirement};
use crate::script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;

#[dom_struct]
pub(crate) struct SVGElement {
    element: Element,
    style_decl: MutNullableDom<CSSStyleDeclaration>,
    dataset: MutNullableDom<DOMStringMap>,
}

impl SVGElement {
    fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGElement {
        SVGElement::new_inherited_with_state(ElementState::empty(), tag_name, prefix, document)
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGElement {
        SVGElement {
            element: Element::new_inherited_with_state(state, tag_name, ns!(svg), prefix, document),
            style_decl: Default::default(),
            dataset: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGElement::new_inherited(tag_name, prefix, document)),
            document,
            proto,
        )
    }

    fn as_element(&self) -> &Element {
        self.upcast::<Element>()
    }
}

impl VirtualMethods for SVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.as_element() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        let element = self.as_element();
        if let (&local_name!("nonce"), mutation) = (attr.local_name(), mutation) {
            match mutation {
                AttributeMutation::Set(_) => {
                    let nonce = &**attr.value();
                    element.update_nonce_internal_slot(nonce.to_owned(), cx.no_gc());
                },
                AttributeMutation::Removed => {
                    element.update_nonce_internal_slot(String::new(), cx.no_gc());
                },
            }
        }

        // The SVG engine rebuilds the render tree from the DOM on every reflow of the root `<svg>` (see `build_svg_tree`).
        self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        matches!(
            attr.local_name(),
            &local_name!("display") |
                &local_name!("fill") |
                &local_name!("fill-opacity") |
                &local_name!("fill-rule") |
                &local_name!("stroke") |
                &local_name!("stroke-width") |
                &local_name!("stroke-linecap") |
                &local_name!("stroke-linejoin") |
                &local_name!("stroke-dasharray") |
                &local_name!("stroke-dashoffset") |
                &local_name!("stroke-miterlimit") |
                &local_name!("stroke-opacity") |
                &local_name!("visibility") |
                &local_name!("opacity") |
                &local_name!("vector-effect") |
                &local_name!("shape-rendering") |
                &local_name!("clip-path") |
                &local_name!("mask") |
                &local_name!("filter") |
                &local_name!("cx") |
                &local_name!("cy") |
                &local_name!("r") |
                &local_name!("rx") |
                &local_name!("ry") |
                &local_name!("x") |
                &local_name!("y") |
                &local_name!("width") |
                &local_name!("height") |
                &local_name!("d") |
                &local_name!("text-anchor") |
                &local_name!("font-size") |
                &local_name!("font-family") |
                &local_name!("font-style") |
                &local_name!("font-weight")
        ) || self
            .super_type()
            .unwrap()
            .attribute_affects_presentational_hints(attr)
    }
}

impl SVGElementMethods<crate::DomTypeHolder> for SVGElement {
    /// <https://html.spec.whatwg.org/multipage/#the-style-attribute>
    fn Style(&self, cx: &mut JSContext) -> DomRoot<CSSStyleDeclaration> {
        self.style_decl.or_init(|| {
            let global = self.owner_window();
            CSSStyleDeclaration::new(
                cx,
                &global,
                CSSStyleOwner::Element(Dom::from_ref(self.upcast())),
                None,
                CSSModificationAccess::ReadWrite,
            )
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dataset>
    fn Dataset(&self, cx: &mut JSContext) -> DomRoot<DOMStringMap> {
        self.dataset
            .or_init(|| DOMStringMap::new(cx, self.as_element()))
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGElement__ownerSVGElement>
    fn GetOwnerSVGElement(&self) -> Option<DomRoot<SVGSVGElement>> {
        let mut ancestor = self.upcast::<Node>().GetParentElement();
        while let Some(element) = ancestor {
            if element.is::<SVGSVGElement>() {
                return Some(DomRoot::downcast(element).unwrap());
            }
            // A `foreignObject` starts a new, foreign document fragment, so an `<svg>` inside it is the outermost `svg` element of its own fragment: the owner-svg ...
            if element.namespace() == &ns!(svg) &&
                element.local_name() == &local_name!("foreignObject")
            {
                return None;
            }
            ancestor = element.upcast::<Node>().GetParentElement();
        }
        None
    }

    // https://html.spec.whatwg.org/multipage/#globaleventhandlers
    global_event_handlers!();

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn Nonce(&self) -> DOMString {
        self.as_element().nonce_value().into()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn SetNonce(&self, cx: &mut JSContext, value: DOMString) {
        self.as_element()
            .update_nonce_internal_slot(String::from(value), cx.no_gc())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    fn Autofocus(&self) -> bool {
        self.element.has_attribute(&local_name!("autofocus"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    fn SetAutofocus(&self, cx: &mut JSContext, autofocus: bool) {
        self.element
            .set_bool_attribute(cx, &local_name!("autofocus"), autofocus);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-focus>
    fn Focus(&self, cx: &mut js::context::JSContext, options: &FocusOptions) {
        // 1. If the allow focus steps given this's node document return false, then return.
        // TODO: Implement this.

        // 2. Run the focusing steps for this.
        if !self
            .upcast::<Node>()
            .run_the_focusing_steps(cx, None, FocusTrigger::Script)
        {
            // The specification seems to imply we should scroll into view even if this element
            // is not a focusable area. No browser does this, so we return early in that case.
            // See https://github.com/whatwg/html/issues/12231.
            return;
        }

        // > 3. If options["focusVisible"] is true, or does not exist but in an
        // >    implementation-defined  way the user agent determines it would be best to do so,
        // >    then indicate focus. TODO: Implement this.
        // TODO: Implement this.

        // > 4. If options["preventScroll"] is false, then scroll a target into view given this,
        // >    "auto", "center", and "center".
        if !options.preventScroll {
            let scroll_axis = ScrollAxisState {
                position: ScrollLogicalPosition::Center,
                requirement: ScrollRequirement::IfNotVisible,
            };
            self.upcast::<Element>().scroll_into_view_with_options(
                cx,
                ScrollBehavior::Smooth,
                scroll_axis,
                scroll_axis,
                None,
                None,
            );
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-blur>
    fn Blur(&self, cx: &mut js::context::JSContext) {
        // TODO: Run the unfocusing steps. Focus the top-level document, not
        //       the current document.
        if !self.as_element().focus_state() {
            return;
        }
        // <https://html.spec.whatwg.org/multipage/#unfocusing-steps>
        self.owner_document().focus_handler().focus(
            cx,
            &FocusableArea::Viewport,
            FocusTrigger::Script,
        );
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-tabindex>
    fn TabIndex(&self) -> i32 {
        self.element.tab_index()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-tabindex>
    fn SetTabIndex(&self, cx: &mut JSContext, tab_index: i32) {
        self.element
            .set_attribute(cx, &local_name!("tabindex"), tab_index.into());
    }
}

impl<'dom> LayoutDom<'dom, SVGElement> {
    pub(crate) fn synthesize_presentational_hints(
        self,
        document: LayoutDom<'dom, Document>,
        push: &mut impl FnMut(PropertyDeclaration),
    ) {
        let element = self.upcast::<Element>();

        if element.is::<SVGSVGElement>() {
            if let Some(width) = element
                .get_attr_for_layout(&ns!(), &local_name!("width"))
                .and_then(AttrValue::as_length_percentage)
            {
                push(PropertyDeclaration::Width(
                    specified::Size::LengthPercentage(NonNegative(width.clone())),
                ));
            }
            if let Some(height) = element
                .get_attr_for_layout(&ns!(), &local_name!("height"))
                .and_then(AttrValue::as_length_percentage)
            {
                push(PropertyDeclaration::Height(
                    specified::Size::LengthPercentage(NonNegative(height.clone())),
                ));
            }
        }
        let url_data = UrlExtraData(document.url_for_layout().get_arc());
        let parsing_mode =
            ParsingMode::ALLOW_UNITLESS_LENGTH | ParsingMode::ALLOW_ALL_NUMERIC_VALUES;
        let mut parser_context = ParserContext::new(
            Origin::Author,
            &url_data,
            Some(CssRuleType::Style),
            parsing_mode,
            document.quirks_mode(),
            Default::default(),
            None,
            None,
            Default::default(),
        );

        self.parse_svg_attribute(
            &mut parser_context,
            "fill",
            longhands::fill::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "fill-opacity",
            longhands::fill_opacity::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "fill-rule",
            longhands::fill_rule::parse_declared,
            push,
        );

        // Font presentation attributes (SVG spec §10.10).
        self.parse_svg_attribute(
            &mut parser_context,
            "font-size",
            longhands::font_size::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "font-family",
            longhands::font_family::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "font-style",
            longhands::font_style::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "font-weight",
            longhands::font_weight::parse_declared,
            push,
        );
        // `letter-spacing` (§10.10) is likewise read from the computed `inherited_text` style by the SVG text shaper, so synthesize the presentation attribute ...
        self.parse_svg_attribute(
            &mut parser_context,
            "letter-spacing",
            longhands::letter_spacing::parse_declared,
            push,
        );

        // Text anchoring (§11.6): `text-anchor` is read by the SVG text builder from the computed `inherited_svg` value, so the presentation attribute must ...
        self.parse_svg_attribute(
            &mut parser_context,
            "text-anchor",
            longhands::text_anchor::parse_declared,
            push,
        );

        self.parse_svg_attribute(
            &mut parser_context,
            "stroke",
            longhands::stroke::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-width",
            longhands::stroke_width::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-linecap",
            longhands::stroke_linecap::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-linejoin",
            longhands::stroke_linejoin::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-dasharray",
            longhands::stroke_dasharray::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-dashoffset",
            longhands::stroke_dashoffset::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-miterlimit",
            longhands::stroke_miterlimit::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "stroke-opacity",
            longhands::stroke_opacity::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "display",
            longhands::display::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "visibility",
            longhands::visibility::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "opacity",
            longhands::opacity::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "vector-effect",
            longhands::vector_effect::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "shape-rendering",
            longhands::shape_rendering::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "clip-path",
            longhands::clip_path::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "mask",
            longhands::mask_image::parse_declared,
            push,
        );
        self.parse_svg_attribute(
            &mut parser_context,
            "filter",
            longhands::filter::parse_declared,
            push,
        );

        // Parse geometry attributes based on element type
        // <circle>: https://svgwg.org/svg2-draft/shapes.html#CircleElement
        if element.downcast::<SVGCircleElement>().is_some() {
            self.parse_svg_attribute(
                &mut parser_context,
                "cx",
                longhands::cx::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "cy",
                longhands::cy::parse_declared,
                push,
            );
            self.parse_svg_attribute(&mut parser_context, "r", longhands::r::parse_declared, push);
        }
        // <ellipse>: https://svgwg.org/svg2-draft/shapes.html#EllipseElement
        if element.downcast::<SVGEllipseElement>().is_some() {
            self.parse_svg_attribute(
                &mut parser_context,
                "cx",
                longhands::cx::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "cy",
                longhands::cy::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "rx",
                longhands::rx::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "ry",
                longhands::ry::parse_declared,
                push,
            );
        }
        // <rect>: https://svgwg.org/svg2-draft/shapes.html#RectElement
        if element.downcast::<SVGRectElement>().is_some() {
            self.parse_svg_attribute(&mut parser_context, "x", longhands::x::parse_declared, push);
            self.parse_svg_attribute(&mut parser_context, "y", longhands::y::parse_declared, push);
            self.parse_svg_attribute(
                &mut parser_context,
                "width",
                longhands::width::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "height",
                longhands::height::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "rx",
                longhands::rx::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "ry",
                longhands::ry::parse_declared,
                push,
            );
        }
        // <image>: https://svgwg.org/svg2-draft/embedded.html#ImageElement
        if element.downcast::<SVGImageElement>().is_some() {
            self.parse_svg_attribute(&mut parser_context, "x", longhands::x::parse_declared, push);
            self.parse_svg_attribute(&mut parser_context, "y", longhands::y::parse_declared, push);
            self.parse_svg_attribute(
                &mut parser_context,
                "width",
                longhands::width::parse_declared,
                push,
            );
            self.parse_svg_attribute(
                &mut parser_context,
                "height",
                longhands::height::parse_declared,
                push,
            );
        }
        // <text>/<tspan>: x/y attributes are per-character lists, but the CSS x/y longhand is single-valued.
        if element.downcast::<SVGTextElement>().is_some() ||
            element.downcast::<SVGTSpanElement>().is_some()
        {
            self.parse_svg_attribute_first(
                &mut parser_context,
                "x",
                longhands::x::parse_declared,
                push,
            );
            self.parse_svg_attribute_first(
                &mut parser_context,
                "y",
                longhands::y::parse_declared,
                push,
            );
        }
        // <path>: https://svgwg.org/svg2-draft/paths.html#PathElement
        if element.downcast::<SVGPathElement>().is_some() {
            // The d CSS property only accepts `none` or `path(<string>)`,
            // but the SVG presentation attribute uses raw path data (e.g. "M0,0 L1,1").
            if let Some(value) = element.get_attr_val_for_layout(&ns!(), &local_name!("d")) {
                if value.eq_ignore_ascii_case("none") {
                    let mut parser = cssparser::Parser::new(value);
                    if let Ok(property) = parser
                        .parse_entirely(|i| longhands::d::parse_declared(&mut parser_context, i))
                    {
                        push(property);
                    }
                } else {
                    // Parse the raw path data directly instead of wrapping it in `path("...")`: SVG path error handling parses until the first error and keeps every ...
                    let (path, _ok) = specified::SVGPathData::parse_bytes(value.as_bytes());
                    if !path.commands().is_empty() {
                        push(PropertyDeclaration::D(specified::DProperty::Path(path)));
                    }
                }
            }
        }
    }

    fn parse_svg_attribute<F>(
        self,
        parser_context: &mut ParserContext,
        attr_name: &str,
        parse: F,
        push: &mut impl FnMut(PropertyDeclaration),
    ) where
        F: for<'i> FnOnce(
            &ParserContext,
            &mut cssparser::Parser<'i>,
        ) -> Result<PropertyDeclaration, style_traits::ParseError>,
    {
        let element = self.upcast::<Element>();
        if let Some(value) = element.get_attr_val_for_layout(&ns!(), &LocalName::from(attr_name)) {
            let mut parser = cssparser::Parser::new(value);
            if let Ok(property) =
                parser.parse_entirely(|parse_input| parse(&*parser_context, parse_input))
            {
                push(property);
                return;
            }
            // Presentation attributes may contain CSS-wide substitution functions such as
            // `var()`. Parse through Stylo's full declaration path so they become
            // `WithVariables` declarations and are substituted during the cascade.
            if let Ok(property_id) = PropertyId::parse(attr_name, parser_context) {
                let mut declarations = SourcePropertyDeclaration::default();
                let mut parser = cssparser::Parser::new(value);
                if PropertyDeclaration::parse_into(
                    &mut declarations,
                    property_id,
                    parser_context,
                    &mut parser,
                )
                .is_ok()
                {
                    let mut drained = declarations.drain();
                    for declaration in drained.declarations {
                        push(declaration);
                    }
                }
            }
        }
    }

    /// Like [`Self::parse_svg_attribute`], but parses only the first component of the attribute value and drops any trailing tokens.
    fn parse_svg_attribute_first<F>(
        self,
        parser_context: &ParserContext,
        attr_name: &str,
        parse: F,
        push: &mut impl FnMut(PropertyDeclaration),
    ) where
        F: for<'i, 't> FnOnce(
            &ParserContext,
            &mut cssparser::Parser<'i>,
        ) -> Result<PropertyDeclaration, style_traits::ParseError>,
    {
        let element = self.upcast::<Element>();
        if let Some(value) = element.get_attr_val_for_layout(&ns!(), &LocalName::from(attr_name)) {
            let mut parser = cssparser::Parser::new(value);
            if let Ok(property) = parse(parser_context, &mut parser) {
                push(property);
            }
        }
    }
}
