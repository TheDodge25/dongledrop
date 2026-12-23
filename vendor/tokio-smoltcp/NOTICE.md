# tokio-smoltcp, vendored

From tokio-smoltcp 0.7.0 on crates.io (https://github.com/spacemeowx2/tokio-smoltcp), by
spacemeowx2, under the MIT or Apache-2.0 licence (DongleDrop uses it under MIT).

Changes for DongleDrop's Android app, where AirDrop runs over a TCP/IP stack inside the app:

- `Net::join_multicast_group`, for mDNS on ff02::fb.
- `TcpListener` keeps four listening sockets, so a connection that arrives while another is
  being accepted isn't refused (smoltcp's listening socket takes one connection), and accepts
  one already in CloseWait.
- `TcpStream::set_nodelay`, `TcpStream::send_queue` and `UdpSocket::set_hop_limit`.
- smoltcp's `multicast` feature.

MIT licence text (from the upstream repository):

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
