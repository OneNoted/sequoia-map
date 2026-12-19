package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sync"
	"time"
)

const (
	handoff      = 8 * time.Second
	commandLimit = 3500 * time.Millisecond
	grace        = 2 * time.Second
)

var valid = regexp.MustCompile("^[a-z0-9-]+$")
var busy = errors.New("writer busy")
var upstream = &http.Transport{
	DialContext:           (&net.Dialer{Timeout: 2 * time.Second}).DialContext,
	ResponseHeaderTimeout: 12 * time.Second,
	IdleConnTimeout:       30 * time.Second,
	MaxIdleConnsPerHost:   32,
}

type group struct {
	mu      sync.Mutex
	current *batch
}

type batch struct {
	count int
	done  chan struct{}
	ctx   context.Context
	cut   context.CancelFunc
}

func (g *group) join() (context.Context, func()) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.current == nil {
		ctx, cut := context.WithCancel(context.Background())
		g.current = &batch{ctx: ctx, cut: cut, done: make(chan struct{})}
	}
	b := g.current
	b.count++
	return b.ctx, func() {
		g.mu.Lock()
		defer g.mu.Unlock()
		b.count--
		if b.count == 0 {
			if g.current == b {
				g.current = nil
			}
			close(b.done)
			b.cut()
		}
	}
}

func (g *group) finish(deadline time.Time) {
	g.mu.Lock()
	b := g.current
	g.current = nil
	g.mu.Unlock()
	if b == nil {
		return
	}
	select {
	case <-b.done:
	case <-time.After(time.Until(deadline)):
		b.cut()
		log.Print("cut stragglers at drain limit")
	}
}

type instance struct {
	name                     string
	url                      *url.URL
	proxy                    *httputil.ReverseProxy
	requests, posts, streams group
}

type service struct {
	kind, port, path string
	mu               sync.Mutex
	live, moving     *instance
	paused, changed  chan struct{}
}

func (s *service) target(name string) *instance {
	u := &url.URL{Scheme: "http", Host: name + s.port}
	proxy := httputil.NewSingleHostReverseProxy(u)
	proxy.Transport = s
	return &instance{name: name, url: u, proxy: proxy}
}

func open(kind, port string) *service {
	path := "/state/" + kind + "/active"
	name, err := os.ReadFile(path)
	if err != nil || !valid.Match(name) {
		log.Fatalf("invalid active %s: %v", kind, err)
	}
	s := &service{kind: kind, port: port, path: path, changed: make(chan struct{})}
	s.live = s.target(string(name))
	return s
}

func (s *service) RoundTrip(req *http.Request) (*http.Response, error) {
	response, err := upstream.RoundTrip(req)
	if err == nil || req.Body != nil || (req.Method != "GET" && req.Method != "HEAD") {
		return response, err
	}
	s.mu.Lock()
	if s.live.url.Host == req.URL.Host {
		changed := s.changed
		s.mu.Unlock()
		select {
		case <-changed:
		case <-req.Context().Done():
			return nil, err
		case <-time.After(handoff):
			return nil, err
		}
		s.mu.Lock()
	}
	host := s.live.url.Host
	s.mu.Unlock()
	retry := req.Clone(req.Context())
	retry.URL.Host = host
	return upstream.RoundTrip(retry)
}

func (s *service) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), 20*time.Second)
	defer cancel()
	post := s.kind != "edge" && r.Method != "GET" && r.Method != "HEAD"
	s.mu.Lock()
	for post && s.paused != nil {
		resumed := s.paused
		s.mu.Unlock()
		select {
		case <-resumed:
		case <-ctx.Done():
			http.Error(w, "deployment timeout", 503)
			return
		}
		s.mu.Lock()
	}
	target := s.live
	group := &target.requests
	if post {
		group = &target.posts
	}
	drain, leave := group.join()
	s.mu.Unlock()
	defer leave()
	rc := http.NewResponseController(w)
	stopped := make(chan struct{})
	stop := context.AfterFunc(drain, func() {
		defer close(stopped)
		cancel()
		rc.SetReadDeadline(time.Now())
		rc.SetWriteDeadline(time.Now())
	})
	defer func() {
		if !stop() {
			<-stopped
		}
	}()
	target.proxy.ServeHTTP(w, r.WithContext(ctx))
}

type streamWriter struct{ http.ResponseWriter }

func (w streamWriter) Write(b []byte) (int, error) {
	rc := http.NewResponseController(w.ResponseWriter)
	rc.SetWriteDeadline(time.Now().Add(grace))
	n, err := w.ResponseWriter.Write(b)
	if err == nil {
		err = rc.Flush()
	}
	rc.SetWriteDeadline(time.Time{})
	return n, err
}

func (s *service) events(w http.ResponseWriter, r *http.Request) {
	var previous *instance
	var leave func()
	var drain context.Context
	defer func() {
		if leave != nil {
			leave()
		}
	}()
	for {
		s.mu.Lock()
		target := s.live
		if s.moving != nil {
			if previous == nil {
				resumed := s.paused
				s.mu.Unlock()
				select {
				case <-resumed:
					continue
				case <-r.Context().Done():
					return
				case <-time.After(handoff + 4*time.Second + grace):
					http.Error(w, "stream timeout", 503)
					return
				}
			}
			target = s.moving
		}
		if target == previous {
			s.mu.Unlock()
			return
		}
		current, done := target.streams.join()
		s.mu.Unlock()
		ctx, cancel := context.WithCancel(r.Context())
		stop := context.AfterFunc(current, cancel)
		var stopOld func() bool
		if drain != nil {
			stopOld = context.AfterFunc(drain, cancel)
		}
		req, _ := http.NewRequestWithContext(ctx, "GET", target.url.String()+"/api/events", nil)
		req.Header = r.Header.Clone()
		req.Header.Del("X-Map-Resume")
		req.Header.Set("Accept-Encoding", "identity")
		if previous != nil {
			req.Header.Set("X-Map-Resume", "1")
		}
		response, err := upstream.RoundTrip(req)
		if stopOld != nil && !stopOld() {
			cancel()
		}
		if err != nil || response.StatusCode != 200 || ctx.Err() != nil {
			if response != nil {
				response.Body.Close()
			}
			stop()
			cancel()
			done()
			if previous == nil {
				http.Error(w, "stream unavailable", 503)
			}
			return
		}
		if previous == nil {
			for key, values := range response.Header {
				w.Header()[key] = values
			}
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.Header().Set("X-Frame-Options", "DENY")
			w.Header().Set("Referrer-Policy", "strict-origin-when-cross-origin")
			w.WriteHeader(200)
		} else {
			leave()
		}
		previous, leave, drain = target, done, current
		idle := time.AfterFunc(35*time.Second, cancel)
		buf := make([]byte, 16*1024)
		for {
			n, readErr := response.Body.Read(buf)
			if n > 0 {
				idle.Reset(35 * time.Second)
				if _, err = (streamWriter{w}).Write(buf[:n]); err != nil {
					break
				}
			}
			if readErr != nil {
				if readErr != io.EOF {
					err = readErr
				}
				break
			}
		}
		idle.Stop()
		response.Body.Close()
		stop()
		cancel()
		if err != nil || r.Context().Err() != nil || current.Err() != nil {
			return
		}
	}
}

func (s *service) command(target *instance, action string, body []byte, deadline time.Time) ([]byte, error) {
	path := "/state/" + s.kind + "/" + target.name + ".sock"
	deadline = earlier(deadline, time.Now().Add(commandLimit))
	d := net.Dialer{Deadline: deadline}
	conn, err := d.Dial("unix", path)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	conn.SetDeadline(deadline)
	if _, err = fmt.Fprintln(conn, action); err != nil {
		return nil, err
	}
	if _, err = conn.Write(body); err != nil {
		return nil, err
	}
	if err = conn.(*net.UnixConn).CloseWrite(); err != nil {
		return nil, err
	}
	data, err := io.ReadAll(conn)
	if err != nil {
		return nil, err
	}
	if string(data) == "busy\n" {
		return nil, busy
	}
	payload, ok := bytes.CutPrefix(data, []byte("ok\n"))
	if !ok {
		return nil, fmt.Errorf("%s refused %s", target.name, action)
	}
	return payload, nil
}

func earlier(a, b time.Time) time.Time {
	if a.Before(b) {
		return a
	}
	return b
}

func (s *service) record(name string) error {
	f, err := os.OpenFile(s.path+".new", os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0644)
	if err != nil {
		return err
	}
	if _, err = f.WriteString(name); err == nil {
		err = f.Sync()
	}
	if e := f.Close(); err == nil {
		err = e
	}
	if err != nil {
		return err
	}
	if err = os.Rename(s.path+".new", s.path); err != nil {
		return err
	}
	dir, err := os.Open(filepath.Dir(s.path))
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}

func (s *service) route(target *instance) {
	s.mu.Lock()
	if s.live != target {
		s.live = target
		close(s.changed)
		s.changed = make(chan struct{})
	}
	s.mu.Unlock()
}

func (s *service) transfer(old, next *instance, cold bool) (err error) {
	s.mu.Lock()
	s.paused = make(chan struct{})
	s.mu.Unlock()
	defer func() {
		s.mu.Lock()
		s.moving = nil
		close(s.paused)
		s.paused = nil
		s.mu.Unlock()
	}()
	old.posts.finish(time.Now().Add(grace))
	deadline := time.Now().Add(handoff)
	taking, recorded := false, false
	defer func() {
		if err == nil || err == busy {
			return
		}
		resume := "start"
		if taking {
			result, e := s.command(next, "cancel", nil, deadline.Add(500*time.Millisecond))
			if e == nil && string(result) == "live" {
				s.route(next)
				err = nil
				return
			}
			if e != nil && recorded && s.kind == "server" {
				resume = "recover"
			}
		}
		next.streams.finish(time.Now())
		if recorded {
			if e := s.record(old.name); e != nil {
				err = errors.Join(err, e)
			}
		}
		if !cold {
			if _, e := s.command(old, resume, nil, deadline.Add(4*time.Second)); e != nil {
				err = errors.Join(err, e)
			}
		}
	}()
	if !cold {
		data, e := s.command(old, "freeze", nil, deadline)
		if e != nil {
			return e
		}
		if _, err = s.command(next, "load", data, deadline); err != nil {
			return err
		}
	}
	if time.Until(deadline) < commandLimit {
		return errors.New("handoff budget exhausted")
	}
	s.mu.Lock()
	s.moving = next
	s.mu.Unlock()
	if s.kind == "server" {
		if !cold {
			end := earlier(time.Now().Add(grace), deadline.Add(-commandLimit))
			if _, err = s.command(old, "drain", nil, end); err == nil {
				old.streams.finish(end)
			} else {
				old.streams.finish(time.Now())
			}
		} else {
			old.streams.finish(time.Now())
		}
	}
	taking = true
	if _, err = s.command(next, "take", nil, deadline); err != nil {
		return err
	}
	recorded = true
	if err = s.record(next.name); err != nil {
		return err
	}
	if _, err = s.command(next, "start", nil, deadline); err != nil {
		return err
	}
	if _, err = s.command(next, "status", nil, deadline); err == nil {
		s.route(next)
	}
	return err
}

func (s *service) swap(name string, cold bool) error {
	old := s.live
	if old.name == name {
		return nil
	}
	next := s.target(name)
	if s.kind != "edge" {
		if _, err := s.command(next, "ping", nil, time.Now().Add(commandLimit)); err != nil {
			return err
		}
		until := time.Now().Add(10 * time.Second)
		for {
			err := s.transfer(old, next, cold)
			if err == nil {
				break
			}
			if err != busy || time.Now().After(until) {
				return err
			}
			time.Sleep(40 * time.Millisecond)
		}
	} else {
		req, _ := http.NewRequest("GET", next.url.String()+"/metrics", nil)
		resp, err := upstream.RoundTrip(req)
		if err != nil {
			return err
		}
		resp.Body.Close()
		if resp.StatusCode != http.StatusForbidden {
			return errors.New("edge failed readiness check")
		}
		if err := s.record(name); err != nil {
			return errors.Join(err, s.record(old.name))
		}
		s.route(next)
	}
	old.requests.finish(time.Now().Add(grace))
	log.Printf("%s: %s -> %s", s.kind, old.name, name)
	return nil
}

func listen(port string, handler http.Handler) {
	server := http.Server{Addr: port, Handler: handler, ReadHeaderTimeout: 5 * time.Second, ReadTimeout: 15 * time.Second, WriteTimeout: 25 * time.Second, IdleTimeout: 60 * time.Second}
	log.Fatal(server.ListenAndServe())
}

func main() {
	edge, server, ingest := open("edge", ":80"), open("server", ":3000"), open("ingest", ":3010")
	go listen(":8080", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Map-Router", "live")
		if r.URL.Path == "/api/events" && r.Method == "GET" {
			server.events(w, r)
			return
		}
		edge.ServeHTTP(w, r)
	}))
	go listen(":3000", server)
	go listen(":3010", ingest)
	services := map[string]*service{"edge": edge, "server": server, "ingest": ingest}
	path := "/state/admin.sock"
	os.Remove(path)
	socket, err := net.Listen("unix", path)
	if err != nil {
		log.Fatal(err)
	}
	var changes sync.Mutex
	admin := http.Server{ReadTimeout: 5 * time.Second, WriteTimeout: 40 * time.Second, IdleTimeout: 5 * time.Second, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !changes.TryLock() {
			http.Error(w, "swap in progress", 409)
			return
		}
		defer changes.Unlock()
		if r.URL.Path == "/idle" {
			return
		}
		q := r.URL.Query()
		s, name := services[q.Get("service")], q.Get("name")
		if s == nil || !valid.MatchString(name) || r.Method != "POST" {
			http.Error(w, "invalid request", 400)
			return
		}
		if err := s.swap(name, q.Get("cold") == "1"); err != nil {
			log.Printf("%s: swap %s: %v", s.kind, name, err)
			http.Error(w, err.Error(), 503)
			return
		}
		fmt.Fprintln(w, name)
	})}
	log.Fatal(admin.Serve(socket))
}
