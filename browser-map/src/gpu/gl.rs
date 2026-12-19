use bytemuck::Pod;
use wasm_bindgen::JsCast;
pub(super) use web_sys::WebGl2RenderingContext as Gl;
use web_sys::{
    HtmlCanvasElement, WebGlBuffer, WebGlFramebuffer, WebGlProgram, WebGlTexture,
    WebGlVertexArrayObject,
};

use crate::frame::{InitError, InitStage};

pub(super) struct Shader {
    name: &'static str,
    source: &'static str,
    blocks: &'static [(&'static str, u32)],
    samplers: &'static [&'static str],
}

include!(concat!(env!("OUT_DIR"), "/shaders.rs"));

pub(super) struct Program {
    gl: Gl,
    program: WebGlProgram,
}

fn failure(detail: impl std::fmt::Display) -> InitError {
    InitError::new(InitStage::Resources, detail)
}

impl Program {
    pub fn new(gl: &Gl, vertex: Shader, fragment: Shader) -> Result<Self, InitError> {
        let program = gl
            .create_program()
            .ok_or_else(|| failure("WebGL program"))?;
        let result = Self {
            gl: gl.clone(),
            program,
        };
        let program = &result.program;
        for (stage, source) in [
            (Gl::VERTEX_SHADER, &vertex),
            (Gl::FRAGMENT_SHADER, &fragment),
        ] {
            let shader = gl
                .create_shader(stage)
                .ok_or_else(|| failure(source.name))?;
            gl.shader_source(&shader, source.source);
            gl.compile_shader(&shader);
            gl.attach_shader(program, &shader);
            gl.delete_shader(Some(&shader));
        }
        gl.link_program(program);
        if gl.get_program_parameter(program, Gl::LINK_STATUS).as_bool() != Some(true) {
            let log = gl.get_program_info_log(program).unwrap_or_default();
            return Err(failure(format!(
                "{} / {}: {log}",
                vertex.name, fragment.name
            )));
        }
        gl.use_program(Some(program));
        for shader in [vertex, fragment] {
            for &(name, slot) in shader.blocks {
                let index = gl.get_uniform_block_index(program, name);
                if index != Gl::INVALID_INDEX {
                    gl.uniform_block_binding(program, index, slot);
                }
            }
            for (unit, name) in shader.samplers.iter().enumerate() {
                let location = gl.get_uniform_location(program, name);
                gl.uniform1i(location.as_ref(), unit as i32);
            }
        }
        Ok(result)
    }

    pub fn bind(&self) {
        self.gl.use_program(Some(&self.program));
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.gl.delete_program(Some(&self.program));
    }
}

pub(super) struct Device {
    pub gl: Gl,
    pub max_side: u32,
    quad: Mesh,
    framebuffer: WebGlFramebuffer,
}

impl Device {
    pub fn new(canvas: &HtmlCanvasElement) -> Result<Self, InitError> {
        let attributes = js_sys::Object::new();
        for name in ["antialias", "depth", "stencil", "preserveDrawingBuffer"] {
            let _ = js_sys::Reflect::set(&attributes, &name.into(), &false.into());
        }
        let gl = canvas
            .get_context_with_context_options("webgl2", &attributes)
            .ok()
            .flatten()
            .and_then(|ctx| ctx.dyn_into::<Gl>().ok())
            .ok_or_else(|| InitError::new(InitStage::Surface, "WebGL2 unavailable"))?;
        let max_side = gl
            .get_parameter(Gl::MAX_TEXTURE_SIZE)
            .ok()
            .and_then(|size| size.as_f64())
            .ok_or_else(|| failure("WebGL texture limits"))? as u32;
        gl.pixel_storei(Gl::UNPACK_ALIGNMENT, 1);
        gl.disable(Gl::DITHER);
        let mut quad = Mesh::vertices(&gl, &[Attribute::Float(2)])?;
        quad.upload(&[[0f32, 0.], [1., 0.], [0., 1.], [1., 1.]]);
        let framebuffer = gl
            .create_framebuffer()
            .ok_or_else(|| failure("WebGL framebuffer"))?;
        Ok(Self {
            gl,
            max_side,
            quad,
            framebuffer,
        })
    }

    pub fn instances(&self, attributes: &'static [Attribute]) -> Result<Mesh, InitError> {
        Mesh::new(&self.gl, attributes, Some(&self.quad))
    }

    pub fn quad(&self) {
        self.quad.draw(Gl::TRIANGLE_STRIP);
    }

    pub fn target(&self, texture: &Texture, level: u32) {
        self.gl
            .bind_framebuffer(Gl::FRAMEBUFFER, Some(&self.framebuffer));
        self.gl.framebuffer_texture_2d(
            Gl::FRAMEBUFFER,
            Gl::COLOR_ATTACHMENT0,
            Gl::TEXTURE_2D,
            Some(&texture.texture),
            level as i32,
        );
    }

    pub fn canvas(&self, width: u32, height: u32) {
        self.gl.bind_framebuffer(Gl::FRAMEBUFFER, None);
        self.gl.viewport(0, 0, width as i32, height as i32);
    }

    pub fn blend(&self, src: u32) {
        self.gl.blend_func_separate(
            src,
            Gl::ONE_MINUS_SRC_ALPHA,
            Gl::ONE,
            Gl::ONE_MINUS_SRC_ALPHA,
        );
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.gl.delete_framebuffer(Some(&self.framebuffer));
    }
}

pub(super) struct Buffer {
    gl: Gl,
    buffer: WebGlBuffer,
}

impl Buffer {
    fn new(gl: &Gl) -> Result<Self, InitError> {
        Ok(Self {
            gl: gl.clone(),
            buffer: gl.create_buffer().ok_or_else(|| failure("WebGL buffer"))?,
        })
    }

    pub fn uniform(gl: &Gl, value: &impl Pod) -> Result<Self, InitError> {
        let buffer = Self::new(gl)?;
        gl.bind_buffer(Gl::UNIFORM_BUFFER, Some(&buffer.buffer));
        gl.buffer_data_with_u8_array(
            Gl::UNIFORM_BUFFER,
            bytemuck::bytes_of(value),
            Gl::DYNAMIC_DRAW,
        );
        Ok(buffer)
    }

    pub fn write(&self, value: &impl Pod) -> u64 {
        let bytes = bytemuck::bytes_of(value);
        self.gl.bind_buffer(Gl::UNIFORM_BUFFER, Some(&self.buffer));
        self.gl
            .buffer_sub_data_with_i32_and_u8_array(Gl::UNIFORM_BUFFER, 0, bytes);
        bytes.len() as u64
    }

    pub fn bind(&self, slot: u32) {
        self.gl
            .bind_buffer_base(Gl::UNIFORM_BUFFER, slot, Some(&self.buffer));
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.gl.delete_buffer(Some(&self.buffer));
    }
}

#[derive(Clone, Copy)]
pub(super) enum Attribute {
    Float(i32),
    Color,
    Uint,
}

impl Attribute {
    fn size(self) -> i32 {
        match self {
            Self::Float(n) => n * 4,
            Self::Color | Self::Uint => 4,
        }
    }
}

pub(super) struct Mesh {
    buffer: Buffer,
    vao: WebGlVertexArrayObject,
    attributes: &'static [Attribute],
    stride: i32,
    capacity: usize,
    pub count: u32,
}

impl Mesh {
    pub fn vertices(gl: &Gl, attributes: &'static [Attribute]) -> Result<Self, InitError> {
        Self::new(gl, attributes, None)
    }

    fn new(
        gl: &Gl,
        attributes: &'static [Attribute],
        quad: Option<&Self>,
    ) -> Result<Self, InitError> {
        let result = Self {
            buffer: Buffer::new(gl)?,
            vao: gl
                .create_vertex_array()
                .ok_or_else(|| failure("WebGL vertex array"))?,
            attributes,
            stride: attributes.iter().map(|a| a.size()).sum(),
            capacity: 0,
            count: 0,
        };
        gl.bind_vertex_array(Some(&result.vao));
        if let Some(quad) = quad {
            quad.configure(0, 0);
        }
        result.configure(u32::from(quad.is_some()), 0);
        Ok(result)
    }

    fn configure(&self, divisor: u32, first: u32) {
        let gl = &self.buffer.gl;
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.buffer.buffer));
        let mut offset = first as i32 * self.stride;
        for (i, attr) in self.attributes.iter().enumerate() {
            let loc = divisor + i as u32;
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_divisor(loc, divisor);
            match *attr {
                Attribute::Float(n) => {
                    gl.vertex_attrib_pointer_with_i32(loc, n, Gl::FLOAT, false, self.stride, offset)
                }
                Attribute::Color => gl.vertex_attrib_pointer_with_i32(
                    loc,
                    4,
                    Gl::UNSIGNED_BYTE,
                    true,
                    self.stride,
                    offset,
                ),
                Attribute::Uint => gl.vertex_attrib_i_pointer_with_i32(
                    loc,
                    1,
                    Gl::UNSIGNED_INT,
                    self.stride,
                    offset,
                ),
            }
            offset += attr.size();
        }
    }

    pub fn upload<T: Pod>(&mut self, data: &[T]) -> u64 {
        assert_eq!(self.stride as usize, size_of::<T>());
        self.count = data.len() as u32;
        if data.is_empty() {
            return 0;
        }
        let gl = &self.buffer.gl;
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.buffer.buffer));
        let bytes = bytemuck::cast_slice(data);
        if bytes.len() > self.capacity {
            self.capacity = bytes.len().next_power_of_two();
            gl.buffer_data_with_i32(Gl::ARRAY_BUFFER, self.capacity as i32, Gl::DYNAMIC_DRAW);
        }
        gl.buffer_sub_data_with_i32_and_u8_array(Gl::ARRAY_BUFFER, 0, bytes);
        bytes.len() as u64
    }

    pub fn draw(&self, mode: u32) {
        let gl = &self.buffer.gl;
        gl.bind_vertex_array(Some(&self.vao));
        gl.draw_arrays(mode, 0, self.count as i32);
    }

    pub fn draw_instances(&self) {
        let gl = &self.buffer.gl;
        gl.bind_vertex_array(Some(&self.vao));
        gl.draw_arrays_instanced(Gl::TRIANGLE_STRIP, 0, 4, self.count as i32);
    }

    pub fn draw_ranges(&self, ranges: &[std::ops::Range<u32>]) {
        let gl = &self.buffer.gl;
        gl.bind_vertex_array(Some(&self.vao));
        for range in ranges {
            self.configure(1, range.start);
            gl.draw_arrays_instanced(Gl::TRIANGLE_STRIP, 0, 4, range.len() as i32);
        }
    }
}

impl Drop for Mesh {
    fn drop(&mut self) {
        self.buffer.gl.delete_vertex_array(Some(&self.vao));
    }
}

pub(super) struct Texture {
    gl: Gl,
    texture: WebGlTexture,
}

impl Texture {
    pub fn new(gl: &Gl, size: (u32, u32), format: u32, levels: u32) -> Option<Self> {
        let texture = Self {
            gl: gl.clone(),
            texture: gl.create_texture()?,
        };
        texture.bind(0);
        gl.tex_storage_2d(
            Gl::TEXTURE_2D,
            levels as i32,
            format,
            size.0 as i32,
            size.1 as i32,
        );
        let min = if levels > 1 {
            Gl::NEAREST_MIPMAP_NEAREST
        } else {
            Gl::NEAREST
        };
        for (name, value) in [
            (Gl::TEXTURE_MIN_FILTER, min),
            (Gl::TEXTURE_MAG_FILTER, Gl::NEAREST),
            (Gl::TEXTURE_WRAP_S, Gl::CLAMP_TO_EDGE),
            (Gl::TEXTURE_WRAP_T, Gl::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameteri(Gl::TEXTURE_2D, name, value as i32);
        }
        Some(texture)
    }

    pub fn bind(&self, unit: u32) {
        self.gl.active_texture(Gl::TEXTURE0 + unit);
        self.gl.bind_texture(Gl::TEXTURE_2D, Some(&self.texture));
    }

    pub fn write(&self, xy: (u32, u32), size: (u32, u32), format: u32, bytes: &[u8]) -> Option<()> {
        self.bind(0);
        self.gl
            .tex_sub_image_2d_with_i32_and_i32_and_u32_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D,
                0,
                xy.0 as i32,
                xy.1 as i32,
                size.0 as i32,
                size.1 as i32,
                format,
                Gl::UNSIGNED_BYTE,
                Some(bytes),
            )
            .ok()
    }

    pub fn glyphs(gl: &Gl, canvas: &HtmlCanvasElement) -> Option<Self> {
        let size = (canvas.width(), canvas.height());
        let texture = Self::new(gl, size, Gl::RGBA8, size.0.max(size.1).ilog2() + 1)?;
        gl.tex_sub_image_2d_with_u32_and_u32_and_html_canvas_element(
            Gl::TEXTURE_2D,
            0,
            0,
            0,
            Gl::RGBA,
            Gl::UNSIGNED_BYTE,
            canvas,
        )
        .ok()?;
        gl.tex_parameteri(
            Gl::TEXTURE_2D,
            Gl::TEXTURE_MIN_FILTER,
            Gl::LINEAR_MIPMAP_LINEAR as i32,
        );
        gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MAG_FILTER, Gl::LINEAR as i32);
        gl.generate_mipmap(Gl::TEXTURE_2D);
        Some(texture)
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        self.gl.delete_texture(Some(&self.texture));
    }
}
